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

/// A `dbus-daemon` of our own, with no service activation.
pub struct PrivateBus {
    daemon: Child,
    pub(super) directory: PathBuf,
    pub(super) address: String,
}

impl PrivateBus {
    pub fn start() -> Self {
        let directory = new_directory();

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
