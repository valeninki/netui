//! A mock of how systemd 262 handles the DNS-over-TLS mode of a link, across resolved and
//! networkd. It knows one link, [`IFINDEX`].
//!
//! Methods, signatures, error names and the order of the checks follow
//! `src/resolve/resolved-link-bus.c`, `src/network/networkd-link-bus.c` and
//! `src/shared/bus-polkit.c`. Serves only this part of networkd, so it cannot be used
//! together with `MockNetworkd`.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use zbus::{
    Connection, Message,
    message::Flags,
    zvariant::{ObjectPath, Value},
};

use super::{Failure, PrivateBus};

/// `wlan3`, the adapter of the mock iwd's station 3.
pub const IFINDEX: i32 = 3;
const LINK_PATH: &str = "/org/freedesktop/resolve1/link/_33";
/// `DNSOverTLS=` in `resolved.conf`.
const GLOBAL: &str = "opportunistic";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Polkit {
    Allows,
    /// The person refuses, or polkit is not running. systemd answers the same.
    Denies,
    HasNoAgent,
    /// The person never answers.
    Waits,
}

#[derive(Clone)]
pub struct Setup {
    pub polkit: Polkit,
    /// Whether networkd manages the link.
    pub managed: bool,
    pub resolved_runs: bool,
    pub networkd_runs: bool,
    /// How long resolved takes to read what networkd wrote. `None` if it never does.
    pub handover: Option<Duration>,
    /// networkd takes over the link this long after resolved has accepted a mode.
    pub takeover: Option<Duration>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            polkit: Polkit::Allows,
            managed: true,
            resolved_runs: true,
            networkd_runs: true,
            handover: Some(Duration::from_millis(100)),
            takeover: None,
        }
    }
}

struct State {
    setup: Setup,
    /// What resolved has for the link. Empty if nothing is set.
    mode: String,
    calls: Vec<String>,
}

pub struct RunningDns(Arc<Mutex<State>>);

impl RunningDns {
    /// The attempts to set a mode, as `<service> <mode>`.
    pub fn calls(&self) -> Vec<String> {
        lock(&self.0).calls.clone()
    }

    pub fn set_polkit(&self, polkit: Polkit) {
        lock(&self.0).setup.polkit = polkit;
    }

    pub fn mode_in_use(&self) -> String {
        in_use(&lock(&self.0))
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("mock DNS state")
}

fn in_use(state: &State) -> String {
    match state.mode.as_str() {
        "" => GLOBAL.into(),
        mode => mode.into(),
    }
}

pub struct MockDns;

impl MockDns {
    pub async fn start(bus: &PrivateBus, setup: Setup) -> RunningDns {
        let runs = [
            ("org.freedesktop.resolve1", setup.resolved_runs),
            ("org.freedesktop.network1", setup.networkd_runs),
        ];
        let state = Arc::new(Mutex::new(State {
            setup,
            mode: String::new(),
            calls: Vec::new(),
        }));
        for (service, _) in runs.into_iter().filter(|(_, runs)| *runs) {
            let served = state.clone();
            let _ = bus
                .serve(service, move |connection, call| {
                    dispatch(connection, call, service, served.clone())
                })
                .await;
        }
        RunningDns(state)
    }
}

async fn dispatch(
    connection: Connection,
    call: Message,
    service: &'static str,
    state: Arc<Mutex<State>>,
) -> zbus::Result<()> {
    let header = call.header();
    let path = header.path().map(|p| p.as_str()).unwrap_or_default();
    let interface = header.interface().map(|i| i.as_str()).unwrap_or_default();
    let member = header.member().map(|m| m.as_str()).unwrap_or_default();
    let is_resolved = service == "org.freedesktop.resolve1";
    let is_manager = path == format!("/{}", service.replace('.', "/"))
        && interface == format!("{service}.Manager");

    let failure = match member {
        "SetLinkDNSOverTLS" if is_manager => {
            let (ifindex, mode): (i32, String) = call.body().deserialize()?;
            match set(&call, is_resolved, ifindex, &mode, &state) {
                Some(Ok(())) => {
                    connection.reply(&header, &()).await?;
                    return follow_up(is_resolved, mode, &state).await;
                }
                Some(Err(failure)) => failure,
                None => return Ok(()),
            }
        }
        "GetLink" if is_manager && is_resolved => match call.body().deserialize()? {
            IFINDEX => {
                let path = ObjectPath::try_from(LINK_PATH)?;
                return connection.reply(&header, &path).await;
            }
            ifindex => no_such_link(ifindex),
        },
        "Get" if path == LINK_PATH && interface == "org.freedesktop.DBus.Properties" => {
            let property: (String, String) = call.body().deserialize()?;
            assert_eq!(
                property,
                ("org.freedesktop.resolve1.Link".into(), "DNSOverTLS".into())
            );
            let mode = in_use(&lock(&state));
            return connection.reply(&header, &Value::from(mode)).await;
        }
        _ => Failure(
            "org.freedesktop.DBus.Error.UnknownMethod",
            format!("Unknown method {member} or interface {interface}."),
        ),
    };

    connection.reply_error(&header, failure.0, &failure.1).await
}

fn no_such_link(ifindex: i32) -> Failure {
    Failure(
        "org.freedesktop.resolve1.NoSuchLink",
        format!("Link {ifindex} not known"),
    )
}

/// `None` if there is no answer.
fn set(
    call: &Message,
    is_resolved: bool,
    ifindex: i32,
    mode: &str,
    state: &Mutex<State>,
) -> Option<Result<(), Failure>> {
    let mut state = lock(state);
    let flags = call.primary_header().flags();
    let name = if is_resolved { "resolved" } else { "networkd" };
    let activates = if flags.contains(Flags::NoAutoStart) {
        ""
    } else {
        " and may start it"
    };
    state.calls.push(format!("{name} {mode:?}{activates}"));

    if ifindex != IFINDEX {
        return Some(Err(no_such_link(ifindex)));
    }
    // networkd has no such check for links it does not manage.
    if is_resolved && state.setup.managed {
        return Some(Err(Failure(
            "org.freedesktop.resolve1.LinkBusy",
            "Link wlan3 is managed.".into(),
        )));
    }
    if !["", "no", "opportunistic", "yes"].contains(&mode) {
        return Some(Err(Failure(
            "org.freedesktop.DBus.Error.InvalidArgs",
            format!("Invalid DNSOverTLS setting: {mode}"),
        )));
    }
    let may_ask = flags.contains(Flags::AllowInteractiveAuth);
    match state.setup.polkit {
        Polkit::Denies => Some(Err(Failure(
            "org.freedesktop.DBus.Error.AccessDenied",
            "Access denied".into(),
        ))),
        Polkit::Waits if may_ask => None,
        Polkit::Allows if may_ask => {
            if is_resolved {
                state.mode = mode.into();
            }
            Some(Ok(()))
        }
        _ => Some(Err(Failure(
            "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
            "Access denied as the requested operation requires interactive authentication. \
             However, interactive authentication has not been enabled by the calling program."
                .into(),
        ))),
    }
}

/// What happens after the reply to a mode that was accepted.
async fn follow_up(is_resolved: bool, mode: String, state: &Mutex<State>) -> zbus::Result<()> {
    let setup = lock(state).setup.clone();
    if is_resolved {
        if let Some(delay) = setup.takeover {
            tokio::time::sleep(delay).await;
            let mut state = lock(state);
            state.setup.managed = true;
            state.mode.clear();
        }
    } else if setup.managed
        && let Some(delay) = setup.handover
    {
        tokio::time::sleep(delay).await;
        lock(state).mode = mode;
    }
    Ok(())
}
