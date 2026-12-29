//! The D-Bus service through which netui changes profiles.
//!
//! [`Interface`] takes the calls, several at a time. It checks the arguments and asks polkit,
//! and passes on what is allowed to the one [`Worker`]. Only that one changes anything, one
//! request after the other.
//!
//! A change is on trial until its caller keeps it. It is undone if the caller says so, leaves
//! the bus or takes too long, and also if the helper is told to stop. If the helper crashes,
//! or cannot undo a change, systemd starts it again, and [`Worker::recover`] does the rest.
//!
//! Once the helper has decided to end, it changes nothing for the calls that are still there.
//! They fail with [`Error::Stopping`], which has a name of its own on the bus, [`STOPPING`],
//! and [`close`] waits until they have that answer.
//!
//! Only one helper runs at a time. It has the name on the bus before it changes anything.

mod polkit;
mod questions;
mod systemd;

use std::{pin::pin, time::Duration};

use futures_util::StreamExt;
use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep, timeout, timeout_at},
};
use zbus::{
    Connection, DBusError,
    fdo::{self, DBusProxy, NameOwnerChangedStream, RequestNameFlags},
    interface,
    message::{Header, Message},
    names::{ErrorName, OwnedUniqueName},
};

use crate::{
    DnsOverTlsMode, DnsServers, InterfaceName, Invalid, Link, Profile, Ssid, StaticAddress,
    bus_error,
    own_file::{self, Directories},
    store::{self, OwnFile, Store},
};
use polkit::Polkit;
use systemd::Systemd;

pub const NAME: &str = "dev.valentinus.netui1";
pub const PATH: &str = "/dev/valentinus/netui1";

/// The name of the error for a call that came too late for this helper. It did nothing for the
/// call, so an `Apply` or a `Remove` can simply be sent again, to the next helper.
///
/// After a `Keep` or a `Revert`, it means that the change is being undone. The next helper
/// does not know about it any more, so there is nothing to send again.
pub const STOPPING: &str = "dev.valentinus.netui1.Error.Stopping";

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// For networkd and resolved to answer, and for polkit to take back a question.
    pub answer: Duration,
    /// For polkit to answer, which can mean that a person types a password.
    pub authorize: Duration,
    /// For a change to be kept. The caller is expected to be much faster, so this is only for
    /// one that hangs.
    pub trial: Duration,
    /// How long the helper goes on running without anything to do.
    pub idle: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            answer: Duration::from_secs(10),
            authorize: Duration::from_secs(120),
            trial: Duration::from_secs(180),
            idle: Duration::from_secs(60),
        }
    }
}

/// The errors of zbus are boxed, because they are much larger than the others.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Invalid(#[from] Invalid),
    #[error("{0}")]
    Argument(&'static str),
    #[error("Not authorized: {0}")]
    NotAuthorized(String),
    #[error("Not authorized: polkit has to ask for a password, but cannot")]
    AuthorizationRequired,
    #[error("Too many requests are waiting for authorization")]
    TooManyQuestions,
    #[error("Canceled before it was authorized")]
    Canceled,
    #[error("Another change has not been kept or undone yet")]
    Busy,
    #[error("There is no change of yours to keep or undo")]
    NoTrial,
    #[error("The caller is gone")]
    CallerLeft,
    #[error("{given} is another name of {name}. A profile needs the main one")]
    OtherName { given: String, name: String },
    #[error("systemd-networkd does not manage {0}")]
    NotManaged(String),
    #[error("{interface} is of type {link_type:?}, which does not go with this profile")]
    OtherType {
        interface: String,
        link_type: String,
    },
    #[error("{0} is not running")]
    NotRunning(&'static str),
    #[error("{0} did not finish in time")]
    NoAnswer(&'static str),
    #[error("{service}: {}", bus_error::text(source))]
    Service {
        service: &'static str,
        source: Box<zbus::Error>,
    },
    /// Only the last step is missing. It is tried again.
    #[error(
        "The previous settings of {interface} are back, but DNS queries may stay unencrypted: \
         {source}"
    )]
    NotReset {
        interface: String,
        source: Box<Error>,
    },
    /// A removal that failed halfway, after networkd was told to load the files.
    #[error("{state}. {leftovers}")]
    HalfRemoved {
        /// Whether the profile still applies.
        state: String,
        leftovers: store::Error,
    },
    #[error("netui-helper is already running")]
    AlreadyRunning,
    #[error("D-Bus: {}", bus_error::text(.0))]
    Bus(Box<zbus::Error>),
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error(transparent)]
    OwnFile(#[from] own_file::Error),
    #[error("The helper is stopping. Try again")]
    Stopping,
}

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        Self::Bus(error.into())
    }
}

impl From<fdo::Error> for Error {
    fn from(error: fdo::Error) -> Self {
        zbus::Error::from(error).into()
    }
}

/// An [`Error`] as the caller gets it.
#[derive(Debug, Error)]
enum CallError {
    #[error(transparent)]
    Standard(#[from] fdo::Error),
    /// With the name [`STOPPING`], so that a caller does not have to compare the text.
    #[error("{0}")]
    Stopping(String),
}

impl From<&Error> for CallError {
    fn from(error: &Error) -> Self {
        let message = error.to_string();
        Self::Standard(match error {
            Error::Stopping => return Self::Stopping(message),
            Error::Invalid(_) | Error::Argument(_) => fdo::Error::InvalidArgs(message),
            Error::NotAuthorized(_) => fdo::Error::AccessDenied(message),
            Error::AuthorizationRequired => fdo::Error::InteractiveAuthorizationRequired(message),
            Error::TooManyQuestions => fdo::Error::LimitsExceeded(message),
            _ => fdo::Error::Failed(message),
        })
    }
}

impl From<Error> for CallError {
    fn from(error: Error) -> Self {
        Self::from(&error)
    }
}

/// By hand, because the derived one would give the standard errors another name.
impl DBusError for CallError {
    fn create_reply(&self, call: &Header<'_>) -> zbus::Result<Message> {
        match self {
            Self::Standard(error) => error.create_reply(call),
            Self::Stopping(message) => Message::error(call, self.name()).build(message),
        }
    }

    fn name(&self) -> ErrorName<'_> {
        match self {
            Self::Standard(error) => error.name(),
            Self::Stopping(_) => ErrorName::from_static_str_unchecked(STOPPING),
        }
    }

    fn description(&self) -> Option<&str> {
        match self {
            Self::Standard(error) => error.description(),
            Self::Stopping(message) => Some(message),
        }
    }
}

/// Offers the service on `bus`, until there is nothing to do for a while or `stop` is ready.
///
/// Only polkit is asked on `polkit_bus`, which has to be another connection.
///
/// If this fails, it has to be started again to finish what is left. In any case, [`close`]
/// has to follow, or calls may get no answer.
pub async fn run(
    bus: Connection,
    polkit_bus: Connection,
    directories: Directories,
    limits: Limits,
    stop: impl Future<Output = ()>,
) -> Result<(), Error> {
    let mut worker = Worker {
        store: Store::open(&directories.netui)?,
        directories,
        systemd: Systemd::new(&bus, limits.answer).await?,
        bus: bus.clone(),
        limits,
        trial: None,
        not_reset: Vec::new(),
    };

    let (sender, mut requests) = mpsc::channel(1);
    let interface = Interface {
        requests: sender,
        polkit: Polkit::new(&polkit_bus, limits).await?,
    };
    bus.object_server().at(PATH, interface).await?;
    // Before the recovery, which would undo what another helper has on trial. Calls can arrive
    // from now on, but wait until the worker takes them.
    take_name(&bus).await?;
    worker.recover().await?;
    worker.work(&mut requests, stop).await?;
    // The next call starts another helper. systemd now tells this one to stop, if it has not
    // yet. `requests` is dropped only after this, which answers the calls that are left. So
    // whoever tries again does not get to this helper.
    bus.release_name(NAME).await?;
    Ok(())
}

/// Closes the bus of a [`run`] that is over, once all calls have an answer.
///
/// zbus sends the answers in tasks of its own, which end with the process.
pub async fn close(bus: Connection, limits: Limits) {
    // The bus may have passed on a call just before the name was released, and zbus drops it
    // if it has not started on it by the time the connection is given up.
    sleep(Duration::from_millis(100)).await;
    // A call can still have to take back a question to polkit, which takes `answer` at most.
    // Without a limit, someone who goes on calling could keep the helper from ending.
    let _ = timeout(limits.answer * 2, bus.graceful_shutdown()).await;
}

/// Fails if another helper has the name. No other one can take it away later. zbus would allow
/// both by default.
async fn take_name(bus: &Connection) -> Result<(), Error> {
    let flags = RequestNameFlags::DO_NOT_QUEUE;
    match bus.request_name_with_flags(NAME, flags).await {
        Ok(_) => Ok(()),
        Err(zbus::Error::NameTaken) => Err(Error::AlreadyRunning),
        Err(error) => Err(error.into()),
    }
}

enum Action {
    Apply(Link, Profile),
    Remove(Link),
    Keep,
    Revert {
        /// Whether an `Apply` of the caller was canceled before it got here.
        has_canceled: bool,
    },
}

struct Request {
    action: Action,
    caller: OwnedUniqueName,
    answer: oneshot::Sender<Result<(), CallError>>,
}

struct Interface {
    requests: mpsc::Sender<Request>,
    polkit: Polkit,
}

/// An empty `ssid` stands for a wired link.
#[interface(name = "dev.valentinus.netui1")]
impl Interface {
    /// Puts a profile into use. The caller has to keep it, or it is undone.
    ///
    /// `address`, `gateway` and each of `dns_servers` are the 4 bytes of an IPv4 address.
    /// Without an address, the first two are empty and `prefix` is 0. `dns_over_tls` is 0 for
    /// the default, 1 for off and 2 for strict.
    #[expect(clippy::too_many_arguments)]
    async fn apply(
        &self,
        interface: &str,
        ssid: Vec<u8>,
        address: Vec<u8>,
        gateway: Vec<u8>,
        prefix: u8,
        dns_servers: Vec<Vec<u8>>,
        dns_over_tls: u8,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(), CallError> {
        let link = parse_link(interface, &ssid)?;
        let profile = Profile {
            address: parse_address(&address, prefix, &gateway)?,
            dns_servers: parse_dns_servers(&dns_servers)?,
            dns_over_tls: parse_dns_over_tls(dns_over_tls)?,
        };
        self.request(Action::Apply(link, profile), &call).await
    }

    /// Takes a profile out of use for good. This need not be kept.
    async fn remove(
        &self,
        interface: &str,
        ssid: Vec<u8>,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(), CallError> {
        let link = parse_link(interface, &ssid)?;
        self.request(Action::Remove(link), &call).await
    }

    /// Keeps the caller's last change.
    async fn keep(&self, #[zbus(header)] call: Header<'_>) -> Result<(), CallError> {
        self.request(Action::Keep, &call).await
    }

    /// Undoes the caller's last change, and cancels one that still waits for authorization.
    async fn revert(&self, #[zbus(header)] call: Header<'_>) -> Result<(), CallError> {
        let has_canceled = false;
        self.request(Action::Revert { has_canceled }, &call).await
    }
}

impl Interface {
    async fn request(&self, mut action: Action, call: &Header<'_>) -> Result<(), CallError> {
        // The worker counts these to know whether a call is in progress.
        let requests = self.requests.clone();
        // The bus sets the sender, so it cannot be forged.
        let caller = call.sender().ok_or(Error::CallerLeft)?.to_owned();
        match &mut action {
            Action::Apply(..) | Action::Remove(_) => {
                let can_be_canceled = matches!(action, Action::Apply(..));
                // Ready when the worker takes no more requests.
                let stopping = requests.closed();
                self.polkit
                    .authorize(&caller, call, can_be_canceled, stopping)
                    .await?;
            }
            // The worker checks that it is the caller's own change.
            Action::Keep => {}
            Action::Revert { has_canceled } => *has_canceled = self.polkit.cancel(&caller).await,
        }

        // An `Apply` can no longer be canceled. Nothing must be waited for before it is on its
        // way to the worker, so that a `Revert` from now on gets there after it.
        let (answer, answered) = oneshot::channel();
        let request = Request {
            action,
            caller: caller.into(),
            answer,
        };
        // If this fails, the request is dropped, and there is no answer either.
        let _ = requests.send(request).await;
        answered.await.map_err(|_| Error::Stopping)?
    }
}

fn parse_link(interface: &str, ssid: &[u8]) -> Result<Link, Error> {
    let interface = InterfaceName::new(interface)?;
    Ok(if ssid.is_empty() {
        Link::Ethernet { interface }
    } else {
        let ssid = Ssid::new(ssid)?;
        Link::Wifi { interface, ssid }
    })
}

fn parse_ip(bytes: &[u8]) -> Result<std::net::Ipv4Addr, Error> {
    let bytes: [u8; 4] = bytes
        .try_into()
        .map_err(|_| Error::Argument("An IPv4 address must have 4 bytes"))?;
    Ok(bytes.into())
}

fn parse_address(
    address: &[u8],
    prefix: u8,
    gateway: &[u8],
) -> Result<Option<StaticAddress>, Error> {
    if address.is_empty() && gateway.is_empty() && prefix == 0 {
        return Ok(None);
    }
    let address = StaticAddress::new(parse_ip(address)?, prefix, parse_ip(gateway)?)?;
    Ok(Some(address))
}

fn parse_dns_servers(servers: &[Vec<u8>]) -> Result<DnsServers, Error> {
    let servers: Result<_, Error> = servers.iter().map(|server| parse_ip(server)).collect();
    Ok(DnsServers::new(servers?)?)
}

fn parse_dns_over_tls(mode: u8) -> Result<DnsOverTlsMode, Error> {
    match mode {
        0 => Ok(DnsOverTlsMode::Default),
        1 => Ok(DnsOverTlsMode::Off),
        2 => Ok(DnsOverTlsMode::Strict),
        _ => Err(Error::Argument("The DNS-over-TLS mode must be 0, 1 or 2")),
    }
}

/// A change that has not been kept yet.
struct Trial {
    link: Link,
    caller: OwnedUniqueName,
    /// Has an item once the caller has left the bus, and ends if the bus itself is gone.
    caller_left: NameOwnerChangedStream,
    deadline: Instant,
}

/// Returns when a change has to be undone. Never, if there is none.
async fn overdue(trial: &mut Option<Trial>) {
    match trial {
        Some(trial) => {
            let _ = timeout_at(trial.deadline, trial.caller_left.next()).await;
        }
        None => std::future::pending().await,
    }
}

/// Why a request was not carried out.
enum Failure {
    /// The helper can go on. What was asked for is not in use, or it is [`Error::NotReset`] or
    /// [`Error::HalfRemoved`].
    Refused(Error),
    /// networkd may be using something else than the files say. The helper has to start over.
    Unfinished(Error),
}

impl Failure {
    fn into_error(self) -> Error {
        match self {
            Self::Refused(error) | Self::Unfinished(error) => error,
        }
    }
}

impl<E: Into<Error>> From<E> for Failure {
    fn from(error: E) -> Self {
        Self::Refused(error.into())
    }
}

struct Worker {
    bus: Connection,
    systemd: Systemd,
    directories: Directories,
    store: Store,
    limits: Limits,
    trial: Option<Trial>,
    /// Links that are back to what was there before, while resolved may still use plain DNS
    /// for them. Their `.swap` directories stay, so that the next helper knows as well.
    not_reset: Vec<Link>,
}

impl Worker {
    /// Undoes what a helper before this one has left on trial, and has networkd load the
    /// files and resolved start over if that one did not get to it.
    async fn recover(&mut self) -> Result<(), Error> {
        let recovery = self.store.recover()?;
        for failure in &recovery.failures {
            eprintln!("{failure}");
        }
        if recovery.must_reload() {
            match self.load(&recovery.changed).await {
                Ok(()) => {}
                // Nobody can be told. It is tried again before the helper ends.
                Err(Failure::Refused(error)) => eprintln!("{error}"),
                Err(Failure::Unfinished(error)) => return Err(error),
            }
        }
        Ok(())
    }

    /// Returns when the helper should end. Nothing may be changed after that.
    async fn work(
        mut self,
        requests: &mut mpsc::Receiver<Request>,
        stop: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        let mut stop = pin!(stop);
        loop {
            tokio::select! {
                // In this order. A change that is made after the helper was told to stop would
                // be undone at once, and requests must not postpone an undo.
                biased;
                () = &mut stop => return self.undo().await.map_err(Failure::into_error),
                // Nobody waits for an answer, so the next helper can try again at once.
                () = overdue(&mut self.trial) => self.undo().await.map_err(Failure::into_error)?,
                Some(request) = requests.recv() => self.handle(request).await?,
                () = sleep(self.limits.idle), if self.trial.is_none() => {
                    if !self.not_reset.is_empty() {
                        self.load(&[]).await.map_err(Failure::into_error)?;
                    }
                    // One sender is the interface's own. The others belong to calls, such as
                    // one that waits for a password.
                    if requests.sender_strong_count() == 1 {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn handle(&mut self, request: Request) -> Result<(), Error> {
        let Request {
            action,
            caller,
            answer,
        } = request;
        let result = match action {
            Action::Apply(link, profile) => self.apply(link, &profile, caller).await,
            Action::Remove(link) => self.remove(&link).await,
            Action::Keep => self.keep(&caller),
            Action::Revert { has_canceled } => self.revert(&caller, has_canceled).await,
        };

        // Nobody may be waiting for the answer any more. If the caller itself is gone, its
        // change is undone.
        match result {
            Ok(()) => {
                let _ = answer.send(Ok(()));
            }
            Err(Failure::Refused(error)) => {
                let _ = answer.send(Err(error.into()));
            }
            Err(Failure::Unfinished(error)) => {
                let _ = answer.send(Err((&error).into()));
                return Err(error);
            }
        }
        Ok(())
    }

    async fn apply(
        &mut self,
        link: Link,
        profile: &Profile,
        caller: OwnedUniqueName,
    ) -> Result<(), Failure> {
        if self.trial.is_some() {
            return Err(Error::Busy.into());
        }
        let caller_left = self.watch(&caller).await?;
        let own = self.own_file(&link, profile).await?;

        self.store.apply(&link, profile, &own)?;
        self.trial = Some(Trial {
            link: link.clone(),
            caller,
            caller_left,
            deadline: Instant::now() + self.limits.trial,
        });

        let loaded = async {
            self.systemd.reload().await?;
            self.systemd.renew_dns(link.interface()).await
        };
        if let Err(error) = loaded.await {
            if let Err(failure) = self.undo().await {
                // The caller is told about the failure that is not over.
                eprintln!("{error}");
                return Err(failure);
            }
            return Err(error.into());
        }
        // This was for every link and server, but only this link is known to have its mode.
        self.not_reset.retain(|other| *other != link);
        Ok(())
    }

    /// Notices when `caller` leaves the bus. Fails if it already has.
    async fn watch(&self, caller: &OwnedUniqueName) -> Result<NameOwnerChangedStream, Error> {
        let bus = DBusProxy::new(&self.bus).await?;
        let left = bus
            .receive_name_owner_changed_with_args(&[(0, caller.as_str())])
            .await?;
        // Only now, so that there is no moment at which it can leave unnoticed.
        if bus.name_has_owner(caller.as_ref().into()).await? {
            Ok(left)
        } else {
            Err(Error::CallerLeft)
        }
    }

    async fn own_file(&self, link: &Link, profile: &Profile) -> Result<OwnFile, Error> {
        let interface = link.interface();
        let description = self.systemd.describe(interface).await?;
        match (link, description.link_type.as_str()) {
            (Link::Ethernet { .. }, "ether") | (Link::Wifi { .. }, "wlan") => {}
            (_, link_type) => {
                return Err(Error::OtherType {
                    interface: interface.as_str().into(),
                    link_type: link_type.into(),
                });
            }
        }
        let Some(file) = description.file else {
            return Err(Error::NotManaged(interface.as_str().into()));
        };
        Ok(self.directories.find(&self.store, &file, profile)?)
    }

    async fn remove(&mut self, link: &Link) -> Result<(), Failure> {
        if self.trial.is_some() {
            return Err(Error::Busy.into());
        }
        let changed = std::slice::from_ref(link);
        match self.store.remove(link) {
            Ok(true) => self.load(changed).await,
            Ok(false) => Ok(()),
            // It is out of use all the same. The caller has to know both what is left and what
            // came of loading the files.
            Err(leftovers @ store::Error::Leftovers(_)) => {
                let half_removed = |state| Error::HalfRemoved { state, leftovers };
                Err(match self.load(changed).await {
                    Ok(()) => {
                        Failure::Refused(half_removed("The profile no longer applies".into()))
                    }
                    Err(Failure::Refused(error)) => {
                        Failure::Refused(half_removed(error.to_string()))
                    }
                    Err(Failure::Unfinished(error)) => Failure::Unfinished(half_removed(format!(
                        "The profile may still apply: {error}"
                    ))),
                })
            }
            Err(error) => Err(error.into()),
        }
    }

    fn keep(&mut self, caller: &OwnedUniqueName) -> Result<(), Failure> {
        let link = self.trial_of(caller)?.link.clone();
        self.store.keep(&link)?;
        self.trial = None;
        Ok(())
    }

    async fn revert(
        &mut self,
        caller: &OwnedUniqueName,
        has_canceled: bool,
    ) -> Result<(), Failure> {
        match self.trial_of(caller) {
            Ok(_) => self.undo().await,
            Err(_) if has_canceled => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn trial_of(&self, caller: &OwnedUniqueName) -> Result<&Trial, Error> {
        self.trial
            .as_ref()
            .filter(|trial| trial.caller == *caller)
            .ok_or(Error::NoTrial)
    }

    /// Goes back to what was there before the change on trial, if there is one.
    async fn undo(&mut self) -> Result<(), Failure> {
        let Some(trial) = self.trial.take() else {
            return Ok(());
        };
        let undone = self.store.undo(&trial.link);
        undone.map_err(|error| Failure::Unfinished(error.into()))?;
        self.load(&[trial.link]).await
    }

    /// Makes networkd use the files as they are now, after going back to what was there for
    /// the links in `changed`, and makes resolved start over for these and earlier ones.
    ///
    /// If only resolved fails, that is an [`Error::NotReset`], and the helper can go on.
    async fn load(&mut self, changed: &[Link]) -> Result<(), Failure> {
        let reloaded = self.systemd.reload().await;
        reloaded.map_err(Failure::Unfinished)?;

        let mut links = std::mem::take(&mut self.not_reset);
        for link in changed {
            if !links.contains(link) {
                links.push(link.clone());
            }
        }
        let mut result = Ok(());
        for link in links {
            if let Err(error) = self.start_over(&link).await {
                result = result.and(Err(error));
                self.not_reset.push(link);
            }
        }
        result?;

        // Only now. Until networkd has loaded the files and resolved has started over, what is
        // left tells `recover` that they still have to.
        if let Err(error) = self.store.clean_up() {
            eprintln!("{error}");
        }
        Ok(())
    }

    /// Makes resolved start over for a link that is back to what was there before.
    async fn start_over(&self, link: &Link) -> Result<(), Error> {
        let interface = link.interface();
        match self.systemd.renew_dns(interface).await {
            Ok(()) => Ok(()),
            // There is no mode to wait for without networkd, or if the interface is gone.
            Err(Error::NotRunning(_)) => Ok(()),
            Err(error) if systemd::is_link_gone(&error) => Ok(()),
            Err(error) => Err(Error::NotReset {
                interface: interface.as_str().into(),
                source: error.into(),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
