//! A private `dbus-daemon` with mock network services on it.
//!
//! Nothing here opens the system or session bus. Every connection is built from the
//! address that the private daemon prints, and links are looked up in a directory of its own.
//!
//! The iwd and networkd mocks answer raw messages. zbus's own object server cannot stand in for iwd:
//! it describes a whole subtree when introspected, while iwd lists only the immediate
//! children, and netui finds iwd's objects by reading that XML.

pub mod attacker;
mod broker;
mod daemon;
pub mod dns;
pub mod helper;
pub mod iwd;
pub mod networkd;
pub mod wpa_supplicant;

use std::{future::Future, os::unix::net::UnixListener, path::PathBuf, time::Duration};

use futures_util::StreamExt;
use zbus::{Connection, Message, MessageStream, message::Type};

use crate::backend::bus::{Bus, Timeouts};
pub use daemon::PrivateBus;
use daemon::{CALL_TIMEOUT, new_directory};

const ACTIVATIONS: &str = "activations";

impl PrivateBus {
    /// A bus that starts `service` when somebody calls it while it is not running, as the real one
    /// does for iwd. All that this one "starts" is a script that leaves a trace.
    pub fn start_with_activation(service: &str) -> Self {
        let directory = new_directory();
        let services = directory.join("services");
        std::fs::create_dir_all(&services).expect("directory");
        let trace = directory.join(ACTIVATIONS);
        let file = format!(
            "[D-BUS Service]\nName={service}\nExec=/bin/sh -c 'echo {service} >> {}'\n",
            trace.display()
        );
        std::fs::write(services.join(format!("{service}.service")), file).expect("file");
        let more = format!("<servicedir>{}</servicedir>", services.display());
        Self::start_in(directory, &more)
    }

    /// Which services the bus was made to start, one per line.
    pub fn activations(&self) -> String {
        self.read(ACTIVATIONS)
    }

    /// How netui itself reaches this bus.
    pub fn bus(&self, timeouts: Timeouts) -> Bus {
        // The adapters of the mock iwd's stations. They must not be found in /sys.
        for ifindex in [3, 4] {
            self.write(
                &format!("net/wlan{ifindex}/ifindex"),
                &format!("{ifindex}\n"),
            );
        }
        Bus::at(&self.address, self.directory.clone(), timeouts)
    }

    /// Writes a file that netui reads in place of a real one, see [`Bus::at`].
    pub fn write(&self, name: &str, text: &str) {
        let path = self.directory.join(name);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("directory");
        std::fs::write(path, text).expect("file");
    }

    /// The text of a file, see [`Self::write`]. Empty if there is none.
    pub fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.directory.join(name)).unwrap_or_default()
    }

    /// For a netui in another process: the address of the bus, and the directory of the files.
    pub fn location(&self) -> (&str, &std::path::Path) {
        (&self.address, &self.directory)
    }

    /// Who has answered on `wlan3`, as the kernel reports it. Anyone else has not.
    pub fn set_reachable(&self, hosts: &[&str]) {
        let mut table = String::from(
            "IP address       HW type     Flags       HW address            Mask     Device\n",
        );
        for host in hosts {
            table.push_str(&format!(
                "{host:<16} 0x1         0x2         02:00:00:00:01:00     *        wlan3\n"
            ));
        }
        self.write("arp", &table);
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
        Bus::at(&address, self.directory.clone(), timeouts)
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

/// A D-Bus error reply: its name and message.
pub struct Failure(pub &'static str, pub String);

/// Wait for `wanted` to return something for a backend event, running `poke` while
/// nothing arrives.
///
/// For networkd, netui subscribes to signals only after it has read the data (`AUDIT.md`, B8), so
/// a single change can be missed. `poke` repeats it until netui is listening.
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
