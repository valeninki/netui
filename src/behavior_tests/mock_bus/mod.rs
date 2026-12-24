//! A private `dbus-daemon` with mock network services on it.
//!
//! Nothing here opens the system or session bus. Every connection is built from the
//! address that the private daemon prints, and links are looked up in a directory of its own.
//!
//! The iwd and networkd mocks answer raw messages. zbus's own object server cannot stand in for iwd:
//! it describes a whole subtree when introspected, while iwd lists only the immediate
//! children, and netui finds iwd's objects by reading that XML.

pub mod dns;
pub mod iwd;
pub mod networkd;
pub mod wpa_supplicant;

use std::{
    future::Future,
    io::{BufRead, BufReader},
    os::unix::net::UnixListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use futures_util::StreamExt;
use zbus::{Connection, Message, MessageStream, connection::Builder, message::Type};

use crate::backend::bus::{Bus, Timeouts};

/// How long a test waits for a mock, so that a broken mock fails it instead of hanging it.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// A `dbus-daemon` of our own, with no service activation.
pub struct PrivateBus {
    daemon: Child,
    directory: PathBuf,
    address: String,
}

impl PrivateBus {
    pub fn start() -> Self {
        let directory = new_directory();

        // The adapters of the mock iwd's stations. They must not be found in /sys.
        for ifindex in [3, 4] {
            let link = directory.join(format!("net/wlan{ifindex}"));
            std::fs::create_dir_all(&link).expect("link directory");
            std::fs::write(link.join("ifindex"), format!("{ifindex}\n")).expect("ifindex");
        }

        // No <servicedir>, so the daemon can never start a real service.
        let config = directory.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                "<busconfig>\n\
                 <type>session</type>\n\
                 <listen>unix:dir={}</listen>\n\
                 <auth>EXTERNAL</auth>\n\
                 <policy context=\"default\">\n\
                 <allow own=\"*\"/>\n\
                 <allow send_destination=\"*\" eavesdrop=\"true\"/>\n\
                 <allow eavesdrop=\"true\"/>\n\
                 </policy>\n\
                 </busconfig>\n",
                directory.display()
            ),
        )
        .expect("bus configuration");

        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon on PATH; `nix develop` provides it");

        let mut address = String::new();
        BufReader::new(daemon.stdout.take().expect("piped stdout"))
            .read_line(&mut address)
            .expect("bus address");
        let address = address.trim().to_owned();
        assert!(
            address.contains(directory.to_str().expect("UTF-8 directory")),
            "not the private bus: {address:?}"
        );

        Self {
            daemon,
            directory,
            address,
        }
    }

    pub async fn connect(&self) -> Connection {
        Builder::address(self.address.as_str())
            .expect("private bus address")
            .method_timeout(CALL_TIMEOUT)
            .build()
            .await
            .expect("private bus connection")
    }

    /// How netui itself reaches this bus.
    pub fn bus(&self, timeouts: Timeouts) -> Bus {
        Bus::at(&self.address, self.directory.join("net"), timeouts)
    }

    /// Own `name` without ever answering a call.
    pub async fn serve_silence(&self, name: &'static str) -> Connection {
        self.serve(name, |_, _| async { Ok(()) }).await
    }

    /// Own `name` on the bus and pass every method call sent to it to `handle`.
    pub async fn serve<H, F>(&self, name: &'static str, handle: H) -> Connection
    where
        H: Fn(Connection, Message) -> F + Send + 'static,
        F: Future<Output = zbus::Result<()>> + Send + 'static,
    {
        let connection = self.connect().await;
        let mut messages = MessageStream::from(&connection);
        connection.request_name(name).await.expect("mock bus name");

        let server = connection.clone();
        tokio::spawn(async move {
            while let Some(Ok(message)) = messages.next().await {
                if message.message_type() == Type::MethodCall {
                    // One task per call: `Connect` waits for netui's agent to answer.
                    let call = handle(server.clone(), message);
                    tokio::spawn(async move { call.await.expect("mock reply") });
                }
            }
        });

        connection
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// A socket that takes connections and never says anything, like a bus that hangs.
pub struct SilentBus {
    _listener: UnixListener,
    directory: PathBuf,
}

impl SilentBus {
    pub fn start() -> Self {
        let directory = new_directory();
        let listener = UnixListener::bind(directory.join("bus")).expect("socket");
        Self {
            _listener: listener,
            directory,
        }
    }

    pub fn bus(&self, timeouts: Timeouts) -> Bus {
        let address = format!("unix:path={}", self.directory.join("bus").display());
        Bus::at(&address, self.directory.join("net"), timeouts)
    }

    /// The bus works from now on: its address leads to `other`.
    pub fn becomes(&self, other: &PrivateBus) {
        let path = other
            .address
            .strip_prefix("unix:path=")
            .and_then(|rest| rest.split(',').next())
            .expect("a socket path");
        let socket = self.directory.join("bus");
        std::fs::remove_file(&socket).expect("the silent socket");
        std::os::unix::fs::symlink(path, socket).expect("link to the other bus");
    }
}

impl Drop for SilentBus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn new_directory() -> PathBuf {
    static CREATED: AtomicU32 = AtomicU32::new(0);
    let directory = std::env::temp_dir().join(format!(
        "netui-bus-{}-{}",
        std::process::id(),
        CREATED.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&directory).expect("bus directory");
    directory
}

/// A D-Bus error reply: its name and message.
pub struct Failure(pub &'static str, pub String);

/// Wait for `wanted` to return something for a backend event, running `poke` while
/// nothing arrives.
///
/// netui subscribes to signals only after it has read the data (`AUDIT.md`, B8), so a
/// single change can be missed. `poke` repeats it until netui is listening.
pub async fn wait_for_event<E, T>(
    events: &mut tokio::sync::mpsc::Receiver<E>,
    mut wanted: impl FnMut(E) -> Option<T>,
    mut poke: impl AsyncFnMut(),
) -> T {
    let waiting = async {
        loop {
            match tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
                Ok(event) => {
                    if let Some(found) = wanted(event.expect("listener stopped")) {
                        return found;
                    }
                }
                Err(_) => poke().await,
            }
        }
    };

    tokio::time::timeout(CALL_TIMEOUT, waiting)
        .await
        .expect("no matching backend event")
}
