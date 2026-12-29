//! The private `dbus-daemon`. The tests of netui-helper use this file as well.

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use zbus::{Connection, connection::Builder};

/// How long a test waits for a mock, so that a broken mock fails it instead of hanging it.
pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(10);

const ACTIVATIONS: &str = "activations";

/// A bus of our own, with no service activation unless a test asks for it. It is a `dbus-daemon`, or a `dbus-broker` if it
/// comes from [`Self::start_broker`].
pub struct PrivateBus {
    pub(super) daemon: Child,
    pub(super) directory: PathBuf,
    pub(super) address: String,
    /// What tells a `dbus-broker` what to do. It ends without that.
    pub(super) _controller: Option<Connection>,
}

impl PrivateBus {
    /// Without a `<servicedir>`, so the daemon can never start a real service.
    pub fn start() -> Self {
        Self::start_in(new_directory(), "")
    }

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
        std::fs::read_to_string(self.directory.join(ACTIVATIONS)).unwrap_or_default()
    }

    /// `more` goes into the configuration of the bus.
    pub(super) fn start_in(directory: PathBuf, more: &str) -> Self {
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
                 {more}\n\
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
            _controller: None,
        }
    }

    pub async fn connect(&self) -> Connection {
        connect(&self.address).await
    }
}

pub(super) async fn connect(address: &str) -> Connection {
    Builder::address(address)
        .method_timeout(CALL_TIMEOUT)
        .build()
        .await
        .expect("private bus connection")
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

pub(super) fn new_directory() -> PathBuf {
    static CREATED: AtomicU32 = AtomicU32::new(0);
    let directory = std::env::temp_dir().join(format!(
        "netui-bus-{}-{}",
        std::process::id(),
        CREATED.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&directory).expect("bus directory");
    directory
}
