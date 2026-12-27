//! The private `dbus-broker`, for what `dbus-daemon` does not let through. The tests of
//! netui-helper use this file as well.
//!
//! `dbus-broker-launch` needs a systemd to talk to, but the broker itself does not. It takes
//! its orders on a socket, and here they come from the test.

use std::{
    os::{
        fd::OwnedFd,
        unix::net::{UnixListener, UnixStream},
    },
    process::{Command, Stdio},
};

use zbus::{Fd, ObjectPath, Variant, connection::Builder};

use super::daemon::{CALL_TIMEOUT, PrivateBus, new_directory};

/// Whether they are allowed and how much that counts, then the name, path, interface, member, type and broadcast of the
/// messages, and the least and most file descriptors in them.
type Messages = (
    bool,
    u64,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    u32,
    u32,
    u64,
    u64,
);
/// The same two, then the names that may be owned, with whether they are only the start of one,
/// and the messages that may be sent and received.
type Rules = (
    bool,
    u64,
    Vec<(bool, u64, bool, &'static str)>,
    Vec<Messages>,
    Vec<Messages>,
);

impl PrivateBus {
    /// Like [`Self::start`], on a `dbus-broker`. This one can start no service at all.
    pub async fn start_broker() -> Self {
        let directory = new_directory();
        let socket = directory.join("bus");
        let listener = UnixListener::bind(&socket).expect("bus socket");
        let (controller, broker_end) = UnixStream::pair().expect("controller socket");
        for nonblocking in [&controller, &broker_end] {
            nonblocking.set_nonblocking(true).expect("socket option");
        }
        listener.set_nonblocking(true).expect("socket option");

        let daemon = Command::new("dbus-broker")
            .args(["--controller", "0"])
            .args(["--machine-id", "0123456789abcdef0123456789abcdef"])
            .stdin(Stdio::from(OwnedFd::from(broker_end)))
            .spawn()
            .expect("dbus-broker on PATH; `nix develop` provides it");

        let controller = Builder::unix_stream(controller)
            .p2p()
            .method_timeout(CALL_TIMEOUT)
            .build()
            .await
            .expect("controller connection");
        let path = ObjectPath::try_from("/org/bus1/DBus/Listener/0").expect("object path");
        controller
            .call_method(
                None::<&str>,
                "/org/bus1/DBus/Broker",
                Some("org.bus1.DBus.Broker"),
                "AddListener",
                &(path, Fd::from(&listener), allow_everything()),
            )
            .await
            .expect("a listening bus");

        Self {
            daemon,
            address: format!("unix:path={}", socket.display()),
            directory,
            _controller: Some(controller),
        }
    }
}

/// The policy, as `policy_registry_import` in the `src/bus/policy.c` of dbus-broker 37 reads it.
fn allow_everything() -> Variant<'static> {
    const EVERY_USER: u32 = u32::MAX;
    const ALLOW: (bool, u64) = (true, 1);

    let (allow, priority) = ALLOW;
    let any: Vec<Messages> = vec![(allow, priority, "", "", "", "", 0, 0, 0, u64::MAX)];
    let rules: Rules = (
        allow,
        priority,
        vec![(allow, priority, true, "")],
        any.clone(),
        any,
    );
    let user_ranges: Vec<(bool, u32, u32, Rules)> = Vec::new();
    let security_labels: Vec<(&str, &str)> = Vec::new();
    Variant::from((
        vec![(EVERY_USER, rules)],
        user_ranges,
        security_labels,
        false,
        "session",
    ))
}
