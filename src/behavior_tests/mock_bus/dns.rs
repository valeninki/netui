//! A mock of how systemd 262 handles the DNS-over-TLS mode of a link, across resolved and
//! networkd. The mode can be set on one link, [`IFINDEX`]. A second one can have DNS servers.
//!
//! Methods, signatures, error names and the order of the checks follow
//! `src/resolve/resolved-link-bus.c`, `src/network/networkd-link-bus.c` and
//! `src/shared/bus-polkit.c`. What resolved remembers about its DNS servers follows
//! `src/resolve/resolved-dns-server.c`. Serves only this part of networkd, so it cannot be
//! used together with `MockNetworkd`.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use zbus::{
    Connection, Message,
    message::Flags,
    zvariant::{ObjectPath, OwnedObjectPath, Value},
};

use super::{Failure, PrivateBus};

/// `wlan3`, the adapter of the mock iwd's station 3.
pub const IFINDEX: i32 = 3;
const LINK_PATH: &str = "/org/freedesktop/resolve1/link/_33";
/// `wlan4`.
const OTHER_IFINDEX: i32 = 4;
const OTHER_LINK_PATH: &str = "/org/freedesktop/resolve1/link/_34";
const SERVER: [u8; 4] = [192, 0, 2, 53];
const AF_INET: i32 = 2;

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
    /// The answer to `ResetServerFeatures`, which is a polkit action of its own.
    pub reset_polkit: Polkit,
    /// When the link gets its DNS server. `None` if it never does.
    pub servers_after: Option<Duration>,
    pub default_route: bool,
    /// `DNSOverTLS=` in `resolved.conf`.
    pub global_mode: &'static str,
    /// The index that resolved gives for a DNS server in `resolved.conf`, if there is one.
    pub global_server: Option<i32>,
    /// `None` if resolved is too old to know delegates.
    pub delegates: Option<usize>,
    /// The indexes with the domain `~.`: 0 for `resolved.conf`, or those of links.
    pub every_name: &'static [i32],
    pub delegates_claim_every_name: bool,
    /// The mode of `wlan4`, if that has a DNS server.
    pub other_link: Option<&'static str>,
    pub resolv_conf: &'static str,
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
            reset_polkit: Polkit::Allows,
            servers_after: Some(Duration::ZERO),
            default_route: true,
            global_mode: "opportunistic",
            global_server: None,
            delegates: Some(0),
            every_name: &[],
            delegates_claim_every_name: false,
            other_link: None,
            resolv_conf: "stub",
        }
    }
}

struct State {
    setup: Setup,
    /// What resolved has for the link. Empty if nothing is set.
    mode: String,
    /// resolved has used the link's DNS server without TLS, and goes on doing so.
    remembers_plain: bool,
    started: Instant,
    calls: Vec<String>,
}

impl State {
    fn in_use(&self) -> &str {
        match self.mode.as_str() {
            "" => self.setup.global_mode,
            mode => mode,
        }
    }

    fn has_server(&self) -> bool {
        let after = self.setup.servers_after;
        after.is_some_and(|after| self.started.elapsed() >= after)
    }

    /// resolved starts over with the link's DNS server, and something is looked up at once. If
    /// the mode allows plain DNS, that is what it ends up with.
    fn forget_features(&mut self) {
        self.remembers_plain = self.has_server() && self.in_use() != "yes";
    }
}

pub struct RunningDns(Arc<Mutex<State>>);

impl RunningDns {
    /// The attempts to set a mode, as `<service> <mode>`, and to reset the server features.
    pub fn calls(&self) -> Vec<String> {
        lock(&self.0).calls.clone()
    }

    pub fn set_polkit(&self, polkit: Polkit) {
        lock(&self.0).setup.polkit = polkit;
    }

    pub fn mode_in_use(&self) -> String {
        lock(&self.0).in_use().into()
    }

    /// Whether a lookup can leave the machine without TLS.
    pub fn sends_plain_queries(&self) -> bool {
        let state = lock(&self.0);
        let setup = &state.setup;
        let uses_global = setup.global_server.is_some()
            || setup.delegates.is_some_and(|delegates| delegates > 0)
            || !(state.has_server() && setup.default_route);
        state.remembers_plain
            || state.in_use() != "yes"
            || uses_global && setup.global_mode != "yes"
            || setup.other_link.is_some_and(|mode| mode != "yes")
            || !["stub", "static"].contains(&setup.resolv_conf)
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("mock DNS state")
}

pub struct MockDns;

impl MockDns {
    pub async fn start(bus: &PrivateBus, setup: Setup) -> RunningDns {
        let runs = [
            ("org.freedesktop.resolve1", setup.resolved_runs),
            ("org.freedesktop.network1", setup.networkd_runs),
        ];
        let mut state = State {
            setup,
            mode: String::new(),
            remembers_plain: false,
            started: Instant::now(),
            calls: Vec::new(),
        };
        state.forget_features();
        let state = Arc::new(Mutex::new(state));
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
            OTHER_IFINDEX if lock(&state).setup.other_link.is_some() => {
                let path = ObjectPath::try_from(OTHER_LINK_PATH)?;
                return connection.reply(&header, &path).await;
            }
            ifindex => no_such_link(ifindex),
        },
        "ResetServerFeatures" if is_manager && is_resolved => match reset(&call, &state) {
            Some(Ok(())) => return connection.reply(&header, &()).await,
            Some(Err(failure)) => failure,
            None => return Ok(()),
        },
        "ListDelegates" if is_manager && is_resolved && lock(&state).setup.delegates.is_some() => {
            let count = lock(&state).setup.delegates.unwrap_or_default();
            let delegate = |number| {
                let path = format!("/org/freedesktop/resolve1/dns_delegate/d{number}");
                Ok((format!("d{number}"), OwnedObjectPath::try_from(path)?))
            };
            let delegates: zbus::Result<Vec<_>> = (0..count).map(delegate).collect();
            return connection.reply(&header, &delegates?).await;
        }
        "Get" if is_resolved && interface == "org.freedesktop.DBus.Properties" => {
            let (interface, name): (String, String) = call.body().deserialize()?;
            let value = property(&lock(&state), path, &interface, &name);
            return connection.reply(&header, &value).await;
        }
        _ => Failure(
            "org.freedesktop.DBus.Error.UnknownMethod",
            format!("Unknown method {member} or interface {interface}."),
        ),
    };

    connection.reply_error(&header, failure.0, &failure.1).await
}

fn property(state: &State, path: &str, interface: &str, name: &str) -> Value<'static> {
    let setup = &state.setup;
    let own = usize::from(state.has_server());
    let other = usize::from(setup.other_link.is_some());
    let on_link = |count| vec![(AF_INET, SERVER.to_vec()); count];
    let object = interface.strip_prefix("org.freedesktop.resolve1.");
    match (path, object, name) {
        ("/org/freedesktop/resolve1", Some("Manager"), "DNSOverTLS") => setup.global_mode.into(),
        ("/org/freedesktop/resolve1", Some("Manager"), "ResolvConfMode") => {
            setup.resolv_conf.into()
        }
        ("/org/freedesktop/resolve1", Some("Manager"), "Domains") => {
            // Only `.` covers every name.
            let mut domains = vec![(0, "corp.example".to_owned(), true)];
            let claimed = setup.every_name.iter();
            domains.extend(claimed.map(|ifindex| (*ifindex, ".".to_owned(), true)));
            domains.into()
        }
        (_, Some("DnsDelegate"), "Domains") => {
            let claims = setup.delegates_claim_every_name;
            let domain = if claims { "." } else { "corp.example" };
            vec![(domain.to_owned(), true)].into()
        }
        ("/org/freedesktop/resolve1", Some("Manager"), "DNS") => {
            let mut servers = Vec::from_iter(setup.global_server);
            servers.extend(vec![IFINDEX; own]);
            servers.extend(vec![OTHER_IFINDEX; other]);
            let server = |ifindex| (ifindex, AF_INET, SERVER.to_vec());
            servers.into_iter().map(server).collect::<Vec<_>>().into()
        }
        (LINK_PATH, Some("Link"), "DNSOverTLS") => state.in_use().to_owned().into(),
        (LINK_PATH, Some("Link"), "DNS") => on_link(own).into(),
        (LINK_PATH, Some("Link"), "DefaultRoute") => {
            (state.has_server() && setup.default_route).into()
        }
        (OTHER_LINK_PATH, Some("Link"), "DNSOverTLS") => {
            setup.other_link.expect("a second link").into()
        }
        (OTHER_LINK_PATH, Some("Link"), "DNS") => on_link(other).into(),
        _ => panic!("netui read {name} of {interface} at {path}"),
    }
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
    let answer = ask_polkit(state.setup.polkit, call);
    if is_resolved && matches!(answer, Some(Ok(()))) && state.mode != mode {
        state.mode = mode.into();
        // resolved builds the link's scope again, and starts over with its servers.
        state.forget_features();
    }
    answer
}

/// `None` if there is no answer.
fn reset(call: &Message, state: &Mutex<State>) -> Option<Result<(), Failure>> {
    let mut state = lock(state);
    state.calls.push("resolved reset".into());
    let answer = ask_polkit(state.setup.reset_polkit, call);
    if matches!(answer, Some(Ok(()))) {
        state.forget_features();
    }
    answer
}

/// `None` if there is no answer.
fn ask_polkit(polkit: Polkit, call: &Message) -> Option<Result<(), Failure>> {
    let may_ask = call
        .primary_header()
        .flags()
        .contains(Flags::AllowInteractiveAuth);
    match polkit {
        Polkit::Denies => Some(Err(Failure(
            "org.freedesktop.DBus.Error.AccessDenied",
            "Access denied".into(),
        ))),
        Polkit::Waits if may_ask => None,
        Polkit::Allows if may_ask => Some(Ok(())),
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
            state.forget_features();
        }
    } else if setup.managed
        && let Some(delay) = setup.handover
    {
        tokio::time::sleep(delay).await;
        // Unlike above, resolved keeps what it has learned about the servers it knows.
        let mut state = lock(state);
        if state.has_server() && state.in_use() != "yes" {
            state.remembers_plain = true;
        }
        state.mode = mode;
    }
    Ok(())
}
