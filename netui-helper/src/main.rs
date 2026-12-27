//! The root helper of netui. systemd starts it when a call for it arrives on the system bus.
//!
//! Only this file knows the real bus and the real directories.

use std::{error::Error, process::ExitCode};

use netui_helper::{
    bus_error,
    own_file::Directories,
    service::{self, Limits},
};
use tokio::signal::unix::{SignalKind, signal};

/// Where networkd looks for `.network` files, in this order. See `systemd.network(5)`.
const NETWORKD: [&str; 4] = [
    "/etc/systemd/network",
    "/run/systemd/network",
    "/usr/local/lib/systemd/network",
    "/usr/lib/systemd/network",
];

/// Where netui's files go. They are gone after a reboot.
const NETUI: &str = "/run/systemd/network";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        // systemd starts the helper again, and that finishes what is left to do.
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = async {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };

    let directories = Directories {
        networkd: NETWORKD.map(Into::into).into(),
        netui: NETUI.into(),
    };
    let failed = |error| bus_error::text(&error);
    let bus = zbus::Connection::system().await.map_err(failed)?;
    let polkit_bus = zbus::Connection::system().await.map_err(failed)?;
    let limits = Limits::default();
    let result = service::run(bus.clone(), polkit_bus, directories, limits, stop).await;
    service::close(bus, limits).await;
    Ok(result?)
}
