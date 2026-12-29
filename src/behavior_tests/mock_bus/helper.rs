//! A mock of `netui-helper` that does what a test tells it to, also what the real one does only
//! if something goes wrong.
//!
//! Follows `netui_helper::service`, which has tests of its own. `profiles.rs` checks that netui
//! and the real one understand each other. The profiles have their effect in [`super::dns`].

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use futures_util::StreamExt;
use netui_helper::{
    DnsOverTlsMode, DnsServers, Profile, StaticAddress,
    service::{NAME, PATH, STOPPING},
};
use zbus::{Connection, Message, fdo::DBusProxy, names::OwnedUniqueName};

use super::{
    Failure, PrivateBus, crashed,
    dns::{self, Polkit, RunningDns, ask_polkit},
};

const FAILED: &str = "org.freedesktop.DBus.Error.Failed";
const NO_TRIAL: &str = "There is no change of yours to keep or undo";

/// What becomes of a call that is allowed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Works,
    /// Nothing is done.
    Fails(&'static str),
    /// The helper ends before it gets to the call, and undoes the trial.
    Stopping,
    /// The helper crashes. The next one undoes the trial.
    Crashes,
    /// It is done, but nobody says so.
    WorksSilently,
}

#[derive(Clone)]
pub struct Script {
    pub polkit: Polkit,
    /// How many times `Apply` meets a helper that is stopping.
    pub stopping: usize,
    pub apply: Reply,
    pub keep: Reply,
    pub revert: Reply,
    pub remove: Reply,
    /// `remove` comes true only after the profile is out of use.
    pub removes_first: bool,
    /// How long `Remove` waits before it does anything.
    pub remove_delay: Duration,
    /// `Remove` works on every other interface.
    pub remove_only_on: Option<&'static str>,
    /// The helper cannot undo anything, also if nobody has asked it to. An `Apply` that fails has
    /// then put the profile into use nevertheless.
    pub cannot_undo: bool,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            polkit: Polkit::Allows,
            stopping: 0,
            apply: Reply::Works,
            keep: Reply::Works,
            revert: Reply::Works,
            remove: Reply::Works,
            removes_first: false,
            remove_delay: Duration::ZERO,
            remove_only_on: None,
            cannot_undo: false,
        }
    }
}

struct Trial {
    caller: OwnedUniqueName,
    ssid: String,
    before: Option<Profile>,
}

struct State {
    script: Script,
    link: Arc<Mutex<dns::State>>,
    trial: Option<Trial>,
    /// Someone who still has to be asked for a password.
    waiting: Option<OwnedUniqueName>,
    calls: Vec<String>,
}

impl State {
    fn undo(&mut self) {
        if let Some(trial) = self.trial.take()
            && !self.script.cannot_undo
        {
            let mut link = dns::lock(&self.link);
            link.set_profile(&trial.ssid, trial.before);
            link.forget_features();
        }
    }

    /// Whether polkit and the trial that is running allow a change. If not, the error is the
    /// answer, or `None` while polkit asks.
    fn allows(&mut self, call: &Message, caller: &OwnedUniqueName) -> Result<(), Option<Failure>> {
        match ask_polkit(self.script.polkit, call) {
            Some(Ok(())) => {}
            Some(Err(Failure(name, _))) => {
                let text = match self.script.polkit {
                    Polkit::Denies => "Not authorized: polkit does not allow it",
                    _ => "Not authorized: polkit has to ask for a password, but cannot",
                };
                return Err(Some(Failure(name, text.into())));
            }
            None => {
                self.waiting = Some(caller.clone());
                return Err(None);
            }
        }
        if self.trial.is_some() {
            let busy = "Another change has not been kept or undone yet";
            return Err(Some(Failure(FAILED, busy.into())));
        }
        Ok(())
    }

    fn is_trial_of(&self, caller: &OwnedUniqueName) -> bool {
        let trial = self.trial.as_ref();
        trial.is_some_and(|trial| trial.caller == *caller)
    }
}

pub struct RunningHelper(Arc<Mutex<State>>);

impl RunningHelper {
    /// Each `Apply` with the network it is for and the one that was joined at that time. On
    /// Ethernet, with the link. Each `Remove` with both.
    pub fn calls(&self) -> Vec<String> {
        lock(&self.0).calls.clone()
    }

    pub fn change(&self, change: impl FnOnce(&mut Script)) {
        change(&mut lock(&self.0).script);
    }

    pub fn has_trial(&self) -> bool {
        lock(&self.0).trial.is_some()
    }

    /// What the real helper does when the time for a trial is over.
    pub fn end_trial(&self) {
        lock(&self.0).undo();
    }

    /// Whether polkit still waits for a password.
    pub fn is_asking(&self) -> bool {
        lock(&self.0).waiting.is_some()
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("mock helper state")
}

pub struct MockHelper;

impl MockHelper {
    pub async fn start(bus: &PrivateBus, script: Script, link: &RunningDns) -> RunningHelper {
        let state = Arc::new(Mutex::new(State {
            script,
            link: link.state(),
            trial: None,
            waiting: None,
            calls: Vec::new(),
        }));
        let served = state.clone();
        let _ = bus
            .serve(NAME, move |connection, call| {
                dispatch(connection, call, served.clone())
            })
            .await;
        RunningHelper(state)
    }
}

type ApplyArguments = (String, Vec<u8>, Vec<u8>, Vec<u8>, u8, Vec<Vec<u8>>, u8);

async fn dispatch(
    connection: Connection,
    call: Message,
    state: Arc<Mutex<State>>,
) -> zbus::Result<()> {
    let header = call.header();
    let caller: OwnedUniqueName = header.sender().expect("a sender").to_owned().into();
    let is_ours = header.path().is_some_and(|path| path.as_str() == PATH)
        && header.interface().is_some_and(|name| name.as_str() == NAME);
    let member = header.member().map(|m| m.to_string()).unwrap_or_default();

    let answer = match member.as_str() {
        "Apply" if is_ours => match call.body().deserialize() {
            Ok(arguments) => apply(&connection, &call, caller, arguments, &state).await,
            Err(error) => Some(Err(Failure(
                "org.freedesktop.DBus.Error.InvalidArgs",
                error.to_string(),
            ))),
        },
        "Remove" if is_ours => match call.body().deserialize() {
            Ok(arguments) => {
                let delay = lock(&state).script.remove_delay;
                tokio::time::sleep(delay).await;
                remove(&connection, &call, caller, arguments, &state)
            }
            Err(error) => Some(Err(Failure(
                "org.freedesktop.DBus.Error.InvalidArgs",
                error.to_string(),
            ))),
        },
        "Keep" if is_ours => end_trial(&caller, true, &state),
        "Revert" if is_ours => end_trial(&caller, false, &state),
        _ => Some(Err(Failure(
            "org.freedesktop.DBus.Error.UnknownMethod",
            format!("Unknown method '{member}'"),
        ))),
    };
    match answer {
        Some(Ok(())) => connection.reply(&header, &()).await,
        Some(Err(Failure(name, text))) => connection.reply_error(&header, name, &text).await,
        None => Ok(()),
    }
}

fn stopping() -> Failure {
    Failure(STOPPING, "The helper is stopping. Try again".into())
}

/// `None` if there is no answer.
async fn apply(
    connection: &Connection,
    call: &Message,
    caller: OwnedUniqueName,
    arguments: ApplyArguments,
    state: &Arc<Mutex<State>>,
) -> Option<Result<(), Failure>> {
    let (interface, ssid, address, gateway, prefix, servers, mode) = arguments;
    let ssid = String::from_utf8(ssid).expect("a name in UTF-8");
    let profile = parse(&address, &gateway, prefix, &servers, mode);

    let (is_joined, handover) = {
        let mut state = lock(state);
        let (joined, name) = {
            let link = dns::lock(&state.link);
            (link.joined(), link.interface())
        };
        assert_eq!(interface, name);
        assert_eq!(ssid.is_empty(), name == "eth0");
        state.calls.push(if ssid.is_empty() {
            format!("Apply {interface}")
        } else {
            let network = joined.unwrap_or("nothing");
            format!("Apply {ssid}, connected to {network}")
        });
        if state.script.stopping > 0 {
            state.script.stopping -= 1;
            return Some(Err(stopping()));
        }
        if let Err(answer) = state.allows(call, &caller) {
            return answer.map(Err);
        }
        match state.script.apply {
            Reply::Fails(text) => {
                if state.script.cannot_undo {
                    let mut link = dns::lock(&state.link);
                    link.set_profile(&ssid, Some(profile));
                    link.mark_on_trial(&ssid);
                }
                return Some(Err(Failure(FAILED, text.into())));
            }
            Reply::Stopping => return Some(Err(stopping())),
            Reply::Crashes => return Some(Err(crashed())),
            Reply::Works | Reply::WorksSilently => {}
        }
        let link = state.link.clone();
        let mut link = dns::lock(&link);
        let before = link.set_profile(&ssid, Some(profile));
        link.mark_on_trial(&ssid);
        state.trial = Some(Trial {
            caller: caller.clone(),
            ssid: ssid.clone(),
            before,
        });
        (joined == Some(ssid.as_str()), link.handover())
    };

    tokio::spawn(undo_without_caller(
        connection.clone(),
        caller,
        state.clone(),
    ));
    if is_joined {
        // The helper waits until resolved has the new settings, and makes it start over.
        tokio::time::sleep(handover.unwrap_or_default()).await;
        let link = lock(state).link.clone();
        dns::lock(&link).forget_features();
    }
    (lock(state).script.apply == Reply::Works).then_some(Ok(()))
}

/// `None` if there is no answer.
fn remove(
    connection: &Connection,
    call: &Message,
    caller: OwnedUniqueName,
    (interface, ssid): (String, Vec<u8>),
    state: &Arc<Mutex<State>>,
) -> Option<Result<(), Failure>> {
    let name = String::from_utf8(ssid.clone()).expect("a name in UTF-8");
    let mut locked = lock(state);
    let state_now = &mut *locked;
    state_now
        .calls
        .push(format!("Remove {interface} {name}").trim().into());
    if state_now.script.stopping > 0 {
        state_now.script.stopping -= 1;
        return Some(Err(stopping()));
    }
    if let Err(answer) = state_now.allows(call, &caller) {
        // The question ends if the caller leaves. `Revert` does not end it.
        tokio::spawn(undo_without_caller(
            connection.clone(),
            caller,
            state.clone(),
        ));
        return answer.map(Err);
    }
    let script = &state_now.script;
    let reply = match script.remove_only_on {
        Some(only) if only != interface => Reply::Works,
        _ => script.remove,
    };
    if matches!(reply, Reply::Works | Reply::WorksSilently) || script.removes_first {
        dns::lock(&state_now.link).remove_profile(&interface, &name);
    }
    match reply {
        Reply::Works => Some(Ok(())),
        Reply::WorksSilently => None,
        Reply::Fails(text) => Some(Err(Failure(FAILED, text.into()))),
        Reply::Stopping => Some(Err(stopping())),
        Reply::Crashes => Some(Err(crashed())),
    }
}

async fn undo_without_caller(
    connection: Connection,
    caller: OwnedUniqueName,
    state: Arc<Mutex<State>>,
) {
    let bus = DBusProxy::new(&connection).await.expect("bus");
    let mut left = bus
        .receive_name_owner_changed_with_args(&[(0, caller.as_str())])
        .await
        .expect("signals");
    if bus
        .name_has_owner(caller.as_ref().into())
        .await
        .unwrap_or(false)
    {
        left.next().await;
    }
    let mut state = lock(&state);
    state.waiting.take_if(|waiting| *waiting == caller);
    if state.is_trial_of(&caller) {
        state.undo();
    }
}

/// `None` if there is no answer.
fn end_trial(
    caller: &OwnedUniqueName,
    keep: bool,
    state: &Mutex<State>,
) -> Option<Result<(), Failure>> {
    let mut state = lock(state);
    state
        .calls
        .push(if keep { "Keep" } else { "Revert" }.into());
    if !keep && state.waiting.take_if(|waiting| waiting == caller).is_some() {
        return Some(Ok(()));
    }
    if !state.is_trial_of(caller) {
        return Some(Err(Failure(FAILED, NO_TRIAL.into())));
    }
    let reply = if keep {
        state.script.keep
    } else {
        state.script.revert
    };
    match reply {
        Reply::Fails(text) => return Some(Err(Failure(FAILED, text.into()))),
        Reply::Stopping => {
            state.undo();
            return Some(Err(stopping()));
        }
        Reply::Crashes => {
            state.undo();
            return Some(Err(crashed()));
        }
        Reply::Works | Reply::WorksSilently => {}
    }
    if keep {
        if let Some(trial) = state.trial.take() {
            dns::lock(&state.link).mark_kept(&trial.ssid);
        }
    } else {
        state.undo();
    }
    (reply == Reply::Works).then_some(Ok(()))
}

fn parse(address: &[u8], gateway: &[u8], prefix: u8, servers: &[Vec<u8>], mode: u8) -> Profile {
    let ip = |bytes: &[u8]| <[u8; 4]>::try_from(bytes).expect("4 bytes").into();
    let has_address = !(address.is_empty() && gateway.is_empty() && prefix == 0);
    let servers = servers.iter().map(|server| ip(server)).collect();
    Profile {
        address: has_address
            .then(|| StaticAddress::new(ip(address), prefix, ip(gateway)).expect("an address")),
        dns_servers: DnsServers::new(servers).expect("DNS servers"),
        dns_over_tls: match mode {
            0 => DnsOverTlsMode::Default,
            1 => DnsOverTlsMode::Off,
            2 => DnsOverTlsMode::Strict,
            mode => panic!("netui sent the mode {mode}"),
        },
    }
}
