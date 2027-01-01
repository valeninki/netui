//! Connects to a Wi-Fi network, disconnects from it and forgets it, together with its profile.
//!
//! This decides when the profile is tried, and what happens to the connection if that fails.
//! Trying, checking and keeping it is up to [`Applier`].
//!
//! Who can apply a profile depends on the link, see [`Manager`].

use netui_helper::{DnsOverTlsMode, Link, Profile};
use tokio::{sync::mpsc, task::AbortHandle};
use zbus::OwnedObjectPath;

use crate::{
    app::App,
    apply::{
        Applier, Removal, Status, cannot_apply, dns_pending_message, finished, links_with_profile,
        mode_not_set, remove_profile, undo_failed,
    },
    backend::{
        BackendError, Passphrase,
        bus::{Bus, Cancel},
        disconnect_network, forget_network, has_saved_namesake,
        helper::NotApplied,
        initiate_connection, iwd_adapter,
        kept::KeptMode,
        networkd::LinkReader,
        require_profile_support,
        resolved::{ChangedAdapters, DnsLink, LinkMode, ModeChange, ServerMemory},
        unkept::{UnkeptModes, forget_leftover, is_on_trial, leftovers},
    },
    event::BackendEvent,
    model::{WifiNetwork, WifiService},
    secret::Secret,
};

/// How an action ended.
pub struct Done {
    pub status: Status,
    /// Only a DoT reset. It runs after the status, and a new action on the adapter ends it.
    pub then: Option<Reset>,
}

impl From<Status> for Done {
    fn from(status: Status) -> Self {
        Self { status, then: None }
    }
}

/// Starts the action that `work` does, unless another is running. This sends its only
/// [`BackendEvent::ActionCompleted`], whatever `work` returns, and then runs the reset. With
/// `adapter`, the task is the last one on that adapter, see [`App::replace_adapter_task`].
pub fn start_action<F>(
    app: &mut App,
    adapter: Option<OwnedObjectPath>,
    work: impl FnOnce(Cancel) -> F,
) where
    F: Future<Output = Done> + Send + 'static,
{
    let Some(cancel) = app.begin_backend_action() else {
        return;
    };
    let action = app.action_number();
    let events = app.backend_event_sender();
    let work = work(cancel);

    let task = tokio::spawn(async move {
        let Done { status, then } = work.await;
        // Nothing may be on trial any more, because the next action can start now.
        let _ = events.send(BackendEvent::ActionCompleted(status)).await;
        if let Some(reset) = then {
            reset.run(action, &events).await;
        }
    });
    if let Some(adapter) = adapter {
        app.replace_adapter_task(adapter, task.abort_handle());
    }
}

/// Without `password`, the user is asked for it if iwd wants one.
pub fn start_connection(app: &mut App, network: WifiNetwork, password: Option<Secret>) {
    let wanted = app.wanted_profile(&network);
    let (bus, events) = (app.bus(), app.backend_event_sender());
    let (changed, unkept) = (app.changed_adapters(), app.unkept_modes());
    let adapter = network.objects.adapter.clone();
    let passphrase = match password {
        Some(password) => Passphrase::Typed(password),
        None => Passphrase::Ask(events.clone()),
    };

    start_action(app, Some(adapter), move |mut cancel| async move {
        let wanted = match wanted {
            Ok(wanted) => wanted,
            Err(error) => return Done::from(Err(format!("Not connected: {error}"))),
        };
        let mut connection = Connection {
            applier: Applier {
                bus,
                events,
                wanted,
                outcome: format!("Connected to {}", network.ssid),
                joined: None,
                network: Some(network.clone()),
            },
            changed,
            unkept,
            network,
        };
        let mut doubt = None;
        if connection.applier.wanted.may_replace {
            match cancel.before(connection.has_other_settings()).await {
                Ok(has_others) => connection.applier.wanted.is_changed = has_others,
                Err(BackendError::Canceled) => return Done::from(Ok(connection.canceled())),
                Err(error) => {
                    doubt = Some(format!(
                        "Not confirmed that the default settings are in use: {error}"
                    ));
                }
            }
        }
        let wanted = &connection.applier.wanted;
        if wanted.is_changed || wanted.profile != Profile::default() {
            let result = connection
                .connect_with_profile(passphrase, &mut cancel)
                .await;
            Done::from(result)
        } else {
            connection.connect(passphrase, doubt, &mut cancel).await
        }
    });
}

pub fn start_disconnection(app: &mut App, network: WifiNetwork) {
    let bus = app.bus();
    let changed = app.changed_adapters();
    let adapter = network.objects.adapter.clone();

    start_action(app, Some(adapter), move |mut cancel| async move {
        let result = disconnect_network(&bus, &network, &mut cancel).await;
        let disconnected = result.is_ok();
        let outcome = format!("Disconnected from {}", network.ssid);
        // iwd may join another network by itself, and that one should not go without DoT
        // only because eduroam has to.
        let must_reset = network.ssid.eq_ignore_ascii_case("eduroam")
            && has_mode_of_netui(&bus, &changed, &network).await;
        let result = match result {
            Ok(()) if must_reset => Ok(dns_pending_message(&outcome)),
            Ok(()) => Ok(outcome.clone()),
            Err(BackendError::Canceled) => Ok(format!(
                "Stopped waiting, {} may still disconnect",
                network.ssid
            )),
            Err(error) => Err(error.to_string()),
        };
        let then = (disconnected && must_reset).then(|| Reset {
            bus,
            changed,
            network,
            outcome,
        });
        Done {
            status: result,
            then,
        }
    });
}

/// Forgets `network`, and then takes out of use what netui has kept for it.
pub fn start_forgetting(app: &mut App, network: WifiNetwork) {
    let adapter = &network.objects.adapter;
    let forgetting = Forgetting {
        bus: app.bus(),
        events: app.backend_event_sender(),
        changed: app.changed_adapters(),
        earlier: app.adapter_task(adapter),
        earlier_elsewhere: app.other_adapter_tasks(adapter),
        network,
    };
    start_action(app, None, move |mut cancel| async move {
        Done::from(forgetting.run(&mut cancel).await)
    });
}

/// Undoes what an earlier netui had on trial when it crashed or was killed. To be called before
/// anything else can change the links.
pub fn undo_leftovers(app: &mut App) {
    let bus = app.bus();
    let leftovers = leftovers(&bus);
    if leftovers.is_empty() {
        return;
    }
    let events = app.backend_event_sender();

    start_action(app, None, move |mut cancel| async move {
        let mut done = Vec::new();
        let mut failed = Vec::new();
        for leftover in leftovers {
            let interface = leftover.interface();
            let text = format!("Undoing the DoT mode of {interface} that nobody has kept...");
            let _ = events.send(BackendEvent::ActionProgress(text)).await;
            match cancel.before(leftover.undo(&bus)).await {
                Ok(true) => done.push(format!(
                    "DoT mode of {interface} undone, because nobody had kept it"
                )),
                Ok(false) => done.push(format!(
                    "DoT mode of {interface} was not kept, but is not in use any more"
                )),
                Err(error) => failed.push(format!(
                    "DoT mode of {interface} not undone, although nobody had kept it: {error}. \
                     The next start of netui tries again"
                )),
            }
        }
        let is_undone = failed.is_empty();
        failed.append(&mut done);
        let text = failed.join(". ");
        Done::from(if is_undone { Ok(text) } else { Err(text) })
    });
}

/// Whether the adapter of `network` has a mode that this netui or an earlier one has set, or may
/// have. An earlier one leaves only what the user has kept.
async fn has_mode_of_netui(bus: &Bus, changed: &ChangedAdapters, network: &WifiNetwork) -> bool {
    changed.contains(&network.objects.adapter)
        // If netui cannot tell, it has to try, and to say so if that fails.
        || !matches!(KeptMode::find(bus, &network.objects.interface).await, Ok(None))
}

/// Takes back the mode that netui has set for another network, after an action that ended with
/// `outcome`.
pub struct Reset {
    bus: Bus,
    changed: ChangedAdapters,
    network: WifiNetwork,
    outcome: String,
}

impl Reset {
    /// `action` is the number of the action that has ended.
    async fn run(self, action: u64, events: &mpsc::Sender<BackendEvent>) {
        let Self {
            bus,
            changed,
            network,
            outcome,
        } = &self;
        let result = match reset_mode(bus, changed, network).await {
            Ok(()) => Ok(format!(
                "{outcome}, DoT reset to default on {}",
                network.objects.interface
            )),
            Err(error) => {
                let failure = mode_not_set(DnsOverTlsMode::Default, &error);
                Err(format!("{failure}. {outcome}"))
            }
        };
        let _ = events
            .send(BackendEvent::DnsOverTlsSet { action, result })
            .await;
    }
}

/// Takes back the mode that netui has set on the adapter of `network`.
async fn reset_mode(
    bus: &Bus,
    changed: &ChangedAdapters,
    network: &WifiNetwork,
) -> Result<(), BackendError> {
    let change = ModeChange::prepare(bus, changed, network, DnsOverTlsMode::Default).await?;
    change.send(false).await?;
    forget_leftover(bus, &network.objects.interface);
    Ok(())
}

/// Who applies the profile of a link.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Manager {
    /// networkd, through `netui-helper`, before the network is joined. So the settings are
    /// there before the first DNS query.
    Networkd,
    /// networkd as well, or nobody. Some of the user's files are for certain networks only, so
    /// this is known once the network is joined.
    KnownAfterJoining,
    /// Only resolved, and only the DNS-over-TLS mode.
    Resolved,
}

/// One attempt to connect. The results are what [`BackendEvent::ActionCompleted`] says.
struct Connection {
    applier: Applier,
    changed: ChangedAdapters,
    unkept: UnkeptModes,
    network: WifiNetwork,
}

impl Connection {
    fn interface(&self) -> &str {
        &self.network.objects.interface
    }

    fn connected(&self) -> &str {
        &self.applier.outcome
    }

    fn canceled(&self) -> String {
        format!("Connection to {} canceled", self.network.ssid)
    }

    async fn join(&self, passphrase: Passphrase, cancel: &mut Cancel) -> Result<(), BackendError> {
        initiate_connection(&self.applier.bus, &self.network, passphrase, cancel).await
    }

    /// Whether the link would use something else than the default settings for the network. The
    /// user has saved those, but netui does not know what was kept before it was started, if that
    /// was a mode or a profile that it could not read.
    async fn has_other_settings(&self) -> Result<bool, BackendError> {
        if self.applier.has_profile().await? {
            return Ok(true);
        }

        let networkd = LinkReader::open(&self.applier.bus, self.interface()).await?;
        match networkd.read().await {
            // The mode is that of the user's own file.
            Ok(setup) if setup.file.is_some() => return Ok(false),
            Ok(_) => {}
            Err(error) if error.is_service_unavailable() => {}
            Err(error) => return Err(error),
        }
        let has_other_mode = async {
            if let Some(kept) = KeptMode::find(&self.applier.bus, self.interface()).await? {
                // That of another network is reset in any case.
                return Ok(kept.ssid == self.network.ssid_bytes);
            }
            if self.changed.contains(&self.network.objects.adapter) {
                return Ok(false);
            }
            let link = DnsLink::open(&self.applier.bus, self.interface()).await?;
            Ok(link.own_mode().await? != LinkMode::UNSET)
        };
        match has_other_mode.await {
            Err(BackendError::ServiceUnavailable { .. }) => Ok(false),
            result => result,
        }
    }

    /// Without a profile. `doubt` is why the network may have one after all.
    async fn connect(
        &self,
        passphrase: Passphrase,
        doubt: Option<String>,
        cancel: &mut Cancel,
    ) -> Done {
        let result = self.join(passphrase, cancel).await;
        let is_connected = result.is_ok();
        let mut outcome = self.connected().to_string();
        if let Some(other) = &self.applier.wanted.elsewhere {
            outcome.push_str(&format!(" without the profile that is only for {other}"));
        }
        // Or the mode of another network would go on applying to this one.
        let must_reset = is_connected
            && has_mode_of_netui(&self.applier.bus, &self.changed, &self.network).await;
        // A mode is certain again once it is reset.
        let is_uncertain = self.applier.wanted.is_uncertain && !must_reset;
        let doubt = doubt.or(is_uncertain.then(|| "Not confirmed which profile is in use".into()));
        let result = match (result, doubt) {
            (Ok(()), Some(doubt)) => Err(format!("{doubt}. {outcome}")),
            (Ok(()), None) if must_reset => Ok(dns_pending_message(&outcome)),
            (Ok(()), None) => Ok(outcome.clone()),
            (Err(BackendError::Canceled), _) => Ok(self.canceled()),
            (Err(error), _) => Err(error.to_string()),
        };
        let then = must_reset.then(|| Reset {
            bus: self.applier.bus.clone(),
            changed: self.changed.clone(),
            network: self.network.clone(),
            outcome,
        });
        Done {
            status: result,
            then,
        }
    }

    async fn connect_with_profile(
        &mut self,
        passphrase: Passphrase,
        cancel: &mut Cancel,
    ) -> Status {
        let mut trial = None;
        // Only for a profile that the user has not asked for.
        let mut not_applied = None;
        let manager = match cancel.before(self.prepare()).await {
            Ok(manager) => Some(manager),
            Err(BackendError::Canceled) => return Ok(self.canceled()),
            Err(error) if self.applier.wanted.is_chosen => {
                return Err(format!("Not connected: {error}"));
            }
            Err(error) => {
                not_applied = Some(cannot_apply(error));
                None
            }
        };
        if manager == Some(Manager::Networkd) && self.applier.wanted.is_changed {
            match self.applier.apply(cancel).await {
                Ok(started) => trial = Some(started),
                Err(failure) if self.must_not_connect_after(&failure) => {
                    return self.not_applied("Not connected", failure);
                }
                Err(failure) => not_applied = Some(failure),
            }
        }

        let is_strict = self.applier.wanted.profile.dns_over_tls == DnsOverTlsMode::Strict;
        let mut memory = if is_strict {
            ServerMemory::read(&self.applier.bus, self.interface()).await
        } else {
            ServerMemory::Empty
        };
        self.applier
            .progress(format!("Connecting to {}...", self.network.ssid))
            .await;
        let joined = memory.watch_during(self.join(passphrase, cancel)).await;
        if let Err(error) = joined {
            let undone = match trial {
                Some(trial) => trial.revert().await,
                None => Ok(()),
            };
            if undone.is_err() {
                self.applier.forget_kept().await;
            }
            return match (error, undone) {
                (BackendError::Canceled, Ok(())) => Ok(self.canceled()),
                (error, Ok(())) => Err(error.to_string()),
                (error, Err(undo_error)) => Err(format!(
                    "{}. Not connected: {error}",
                    undo_failed(&undo_error)
                )),
            };
        }
        if let Some(failure) = not_applied {
            return self.not_applied(self.connected(), failure);
        }

        let is_managed = match manager {
            Some(Manager::Networkd) => true,
            Some(Manager::Resolved) | None => false,
            Some(Manager::KnownAfterJoining) => match cancel.before(self.is_managed_now()).await {
                Ok(is_managed) => is_managed,
                Err(error)
                    if self.applier.wanted.is_chosen || matches!(error, BackendError::Canceled) =>
                {
                    return self.leave_again(cannot_apply(error)).await;
                }
                Err(error) => return self.not_applied(self.connected(), cannot_apply(error)),
            },
        };
        if !is_managed {
            if self.applier.sets_ip() {
                return self.leave_again(cannot_apply(self.unmanaged())).await;
            }
            self.applier.joined = Some(self.network.clone());
            let (network, changed) = (&self.network, &self.changed);
            let used = self
                .applier
                .use_resolved(network, changed, &self.unkept, cancel);
            return match used.await {
                Ok(status) => status,
                Err(error) => self.not_sent(error, cancel).await,
            };
        }
        if manager == Some(Manager::KnownAfterJoining) && self.applier.wanted.is_changed {
            match self.applier.apply(cancel).await {
                Ok(started) => trial = Some(started),
                Err(failure) if self.must_not_connect_after(&failure) => {
                    return self.leave_again(failure).await;
                }
                Err(failure) => return self.not_applied(self.connected(), failure),
            }
            // The helper has made resolved start over, because the link was already up.
            memory = ServerMemory::Empty;
        }
        self.applier.use_networkd(trial, &memory, cancel).await
    }

    /// Finds out who can apply the profile. Fails if that is nobody, before anything has
    /// changed and before anyone is asked for a password.
    async fn prepare(&self) -> Result<Manager, BackendError> {
        require_profile_support(&self.applier.bus, &self.network, self.applier.sets_ip()).await?;

        let networkd = LinkReader::open(&self.applier.bus, self.interface()).await?;
        let is_managed = match networkd.read().await {
            Ok(setup) => {
                let files = self.applier.bus.network_files();
                let search = tokio::task::spawn_blocking(move || files.depend_on_network());
                // Joining first is right in any case, only not as early.
                if search.await.unwrap_or(true) {
                    return Ok(Manager::KnownAfterJoining);
                }
                setup.file.is_some()
            }
            // It is not running.
            Err(error) if error.is_service_unavailable() => false,
            Err(error) => return Err(error),
        };
        if is_managed {
            Ok(Manager::Networkd)
        } else if self.applier.sets_ip() {
            Err(self.unmanaged())
        } else {
            Ok(Manager::Resolved)
        }
    }

    fn unmanaged(&self) -> BackendError {
        BackendError::Unmanaged {
            interface: self.interface().into(),
        }
    }

    async fn is_managed_now(&self) -> Result<bool, BackendError> {
        let networkd = LinkReader::open(&self.applier.bus, self.interface()).await?;
        let patience = self.applier.bus.timeouts.call;
        networkd.is_managed_on(&self.network.ssid, patience).await
    }

    /// Without the settings that the user asked for, a connection could do harm. For example,
    /// it would send DNS queries without encryption.
    fn must_not_connect_after(&self, failure: &NotApplied) -> bool {
        self.applier.wanted.is_chosen
            || matches!(failure.reason, BackendError::Canceled)
            // Then it is not known what the connection would use.
            || failure.undone.is_err()
    }

    /// `state` says whether netui is connected.
    fn not_applied(&self, state: &str, failure: NotApplied) -> Status {
        let NotApplied { reason, undone, .. } = failure;
        match (reason, undone) {
            (BackendError::Canceled, Ok(())) => Ok(self.canceled()),
            (reason, Ok(())) => Err(format!("Profile not applied: {reason}. {state}")),
            (reason, Err(error)) => {
                let undo_failed = undo_failed(&error);
                Err(format!(
                    "Profile not applied: {reason}. {undo_failed}. {state}"
                ))
            }
        }
    }

    /// Disconnects, because the profile could only be tried after joining, and that failed.
    async fn leave_again(&self, failure: NotApplied) -> Status {
        let left = disconnect_network(&self.applier.bus, &self.network, &mut Cancel::never()).await;
        match left {
            Ok(()) => self.not_applied("Disconnected again", failure),
            Err(error) => {
                let state = format!("Still connected without it: {error}");
                let reason = failure.reason.to_string();
                Err(match failure.undone {
                    Ok(()) => format!("Profile not applied: {reason}. {state}"),
                    Err(error) => format!("{}. {state}", undo_failed(&error)),
                })
            }
        }
    }

    /// The mode was not sent to resolved because of `error`, so the link has the one it had.
    async fn not_sent(&self, error: BackendError, cancel: &Cancel) -> Status {
        let is_canceled = matches!(error, BackendError::Canceled) && cancel.is_requested();
        if is_canceled && !self.unkept.is_closed() {
            let connection = self.applier.require_connection().await;
            if matches!(connection, Err(BackendError::ConnectionLost { .. })) {
                return Ok(self.canceled());
            }
            return self.leave_again(cannot_apply(error)).await;
        }
        // Quitting is no reason to disconnect.
        let failure = mode_not_set(self.applier.wanted.profile.dns_over_tls, &error);
        let outcome = self.applier.outcome_without_profile(false).await;
        Err(format!("{failure}. {outcome}"))
    }
}

/// What netui has kept for a network on one interface.
enum Kept {
    /// For networkd, by the helper.
    Profile(Link),
    /// A DNS-over-TLS mode in resolved, on a link that networkd does not manage.
    Mode,
    /// There may be something, but this is why netui cannot tell.
    Unknown(String),
}

/// One attempt to forget a network. The Wi-Fi service comes first: without its profile, a network
/// that is still saved could be joined with other settings than the user has asked for.
struct Forgetting {
    bus: Bus,
    events: mpsc::Sender<BackendEvent>,
    changed: ChangedAdapters,
    /// What is left of the last connection or disconnection on the adapter of the network.
    earlier: Option<AbortHandle>,
    /// The same for the other adapters.
    earlier_elsewhere: Vec<AbortHandle>,
    network: WifiNetwork,
}

impl Forgetting {
    async fn run(&self, cancel: &mut Cancel) -> Status {
        let ssid = &self.network.ssid;
        if cancel.before(finished(self.earlier.clone())).await.is_err() {
            return Ok("Forget canceled".into());
        }
        match forget_network(&self.bus, &self.network, cancel).await {
            Ok(()) => {}
            Err(BackendError::Canceled) => {
                let has_profile = self.links().await.is_ok_and(|links| !links.is_empty());
                let profile = if has_profile {
                    ". Its profile stays"
                } else {
                    ""
                };
                return Ok(format!(
                    "Stopped waiting, {ssid} may still be forgotten{profile}"
                ));
            }
            Err(error) => return Err(error.to_string()),
        }

        let namesake = has_saved_namesake(&self.bus, &self.network);
        let reason = match cancel.before(namesake).await {
            Ok(false) => return self.remove_all(cancel).await,
            Ok(true) => {
                let kept = self.kept().await;
                let has_profile = kept
                    .iter()
                    .any(|(_, kept)| !matches!(kept, Kept::Unknown(_)));
                let profile = if has_profile {
                    ". Its profile stays for another saved network of that name"
                } else {
                    ""
                };
                return Ok(format!("Network {ssid} forgotten{profile}"));
            }
            Err(BackendError::Canceled) => BackendError::Canceled.to_string(),
            Err(error) => {
                format!("cannot tell whether another saved network has that name: {error}")
            }
        };
        let left = self.kept().await.into_iter().map(|(interface, kept)| {
            let removal = match &kept {
                Kept::Unknown(error) => Removal::Unconfirmed(error.clone()),
                Kept::Profile(_) | Kept::Mode => Removal::StillApplies(reason.clone()),
            };
            (interface, kept, removal)
        });
        self.report(&left.collect::<Vec<_>>()).await
    }

    /// Whether what was kept for the network on `interface` goes with it. iwd forgets a network for
    /// every adapter, wpa_supplicant only for its own.
    fn concerns(&self, interface: &str) -> bool {
        let objects = &self.network.objects;
        objects.service == WifiService::Iwd || interface == objects.interface
    }

    /// The links that have a profile for the network.
    async fn links(&self) -> Result<Vec<Link>, BackendError> {
        let mut links = links_with_profile(&self.bus, &self.network.ssid_bytes).await?;
        links.retain(|link| self.concerns(link.interface().as_str()));
        Ok(links)
    }

    /// Everything that is kept for the network, with the interface.
    async fn kept(&self) -> Vec<(String, Kept)> {
        let own = &self.network.objects.interface;
        let mut found = Vec::new();
        match self.links().await {
            Ok(links) => found.extend(links.into_iter().map(|link| {
                let interface = link.interface().as_str().to_owned();
                (interface, Kept::Profile(link))
            })),
            Err(error) => found.push((own.clone(), Kept::Unknown(error.to_string()))),
        }
        let ssid = &self.network.ssid_bytes;
        let mut interfaces = KeptMode::interfaces(&self.bus, ssid);
        // What could not be written down.
        interfaces.extend(self.changed.interfaces(ssid));
        // The mode of an interface that is gone is gone as well.
        interfaces.retain(|interface| self.bus.links().join(interface).exists());
        interfaces.sort();
        interfaces.dedup();
        interfaces.retain(|interface| self.concerns(interface));
        for interface in interfaces {
            if let Some(kept) = self.kept_mode(&interface).await {
                found.push((interface, kept));
            }
        }
        // The adapter that the user has seen comes first.
        found.sort_by(|(left, _), (right, _)| (left != own, left).cmp(&(right != own, right)));
        found
    }

    /// [`Kept::Mode`] if `interface` has one for the network right now.
    async fn kept_mode(&self, interface: &str) -> Option<Kept> {
        match self.has_mode(interface).await {
            // It may be the same mode, but it is not the one of this network.
            _ if is_on_trial(&self.bus, interface) => Some(Kept::Unknown(
                "another netui has a mode on trial there".into(),
            )),
            Ok(true) => Some(Kept::Mode),
            Ok(false) => None,
            Err(error) => Some(Kept::Unknown(error.to_string())),
        }
    }

    /// Whether `interface` has a mode that was kept for the network, and that networkd has nothing
    /// to do with.
    async fn has_mode(&self, interface: &str) -> Result<bool, BackendError> {
        let networkd = LinkReader::open(&self.bus, interface).await?;
        match networkd.read().await {
            Ok(setup) if setup.file.is_some() => return Ok(false),
            Ok(_) => {}
            Err(error) if error.is_service_unavailable() => {}
            Err(error) => return Err(error),
        }
        let ssid = &self.network.ssid_bytes;
        let has_mode = async {
            let link = DnsLink::open(&self.bus, interface).await?;
            // What is written down can be outdated, or newer because of another netui. If the two
            // do not agree, the mode may be that of a network that still needs it.
            let owner = self.changed.owner(&link).await?;
            let written = KeptMode::find(&self.bus, interface)
                .await?
                .map(|kept| kept.ssid);
            let owners: Vec<_> = owner.into_iter().chain(written).collect();
            Ok::<_, BackendError>(!owners.is_empty() && owners.iter().all(|owner| owner == ssid))
        };
        match has_mode.await {
            Ok(has_mode) => Ok(has_mode),
            Err(error) if error.is_service_unavailable() => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// After the Wi-Fi service has forgotten the network, and no other one has its name.
    async fn remove_all(&self, cancel: &mut Cancel) -> Status {
        let ssid = &self.network.ssid;
        let own = &self.network.objects.interface;
        let mut found = self.kept().await;
        if found.iter().any(|(interface, _)| interface != own) {
            // If the user cancels this, nothing below asks a service for anything.
            for task in &self.earlier_elsewhere {
                let _ = cancel.before(finished(Some(task.clone()))).await;
            }
            found = self.kept().await;
        }

        let mut results = Vec::new();
        for (interface, mut kept) in found {
            if matches!(kept, Kept::Mode) {
                // Someone can have taken minutes to type the password for the one before.
                match self.kept_mode(&interface).await {
                    Some(now) => kept = now,
                    None => continue,
                }
            }
            let removal = match &kept {
                Kept::Profile(link) => {
                    self.progress(format!("Removing the profile of {ssid} on {interface}..."))
                        .await;
                    remove_profile(&self.bus, link, None, &self.events, cancel).await
                }
                Kept::Mode => {
                    self.progress(format!("Resetting DoT on {interface}..."))
                        .await;
                    self.reset_mode_on(&interface, cancel).await
                }
                Kept::Unknown(error) => Removal::Unconfirmed(error.clone()),
            };
            results.push((interface, kept, removal));
        }

        let uncertain = results
            .iter()
            .filter(|(.., removal)| *removal != Removal::Done);
        let event = BackendEvent::NetworkForgotten {
            ssid: self.network.ssid_bytes.clone(),
            interface: (self.network.objects.service != WifiService::Iwd).then(|| own.clone()),
            uncertain: uncertain.map(|(interface, ..)| interface.clone()).collect(),
        };
        let _ = self.events.send(event).await;
        self.report(&results).await
    }

    async fn progress(&self, text: String) {
        let _ = self.events.send(BackendEvent::ActionProgress(text)).await;
    }

    async fn reset_mode_on(&self, interface: &str, cancel: &mut Cancel) -> Removal {
        let reset = async {
            let mut network = self.network.clone();
            let objects = &mut network.objects;
            if objects.interface != interface {
                objects.adapter = iwd_adapter(&self.bus, interface).await?;
                objects.interface = interface.into();
            }
            reset_mode(&self.bus, &self.changed, &network).await
        };
        let is_asked = !cancel.is_requested();
        let result = if is_asked {
            cancel.before(reset).await
        } else {
            Err(BackendError::Canceled)
        };
        match result {
            Ok(()) => Removal::Done,
            Err(error) => Removal::failed(&error, is_asked, self.has_mode(interface).await),
        }
    }

    /// The status once the network is forgotten. If it cannot give every reason, the log does.
    async fn report(&self, results: &[(String, Kept, Removal)]) -> Status {
        let ssid = &self.network.ssid;
        let names = |filter: &dyn Fn(&Kept, &Removal) -> bool| {
            let mut names: Vec<_> = results
                .iter()
                .filter(|(_, kept, removal)| filter(kept, removal))
                .map(|(interface, ..)| interface.as_str())
                .collect();
            names.dedup();
            names
        };
        let problems: Vec<_> = results
            .iter()
            .filter(|(.., removal)| *removal != Removal::Done)
            .collect();

        let [(interface, _, first), others @ ..] = &problems[..] else {
            let mut status = format!("Network {ssid} forgotten");
            let removed = names(&|kept, _| matches!(kept, Kept::Profile(_)));
            match removed[..] {
                [] => {}
                [_] => status.push_str(", profile removed"),
                _ => status.push_str(&format!(", profiles removed on {}", join(&removed))),
            }
            let reset = names(&|kept, _| matches!(kept, Kept::Mode));
            if !reset.is_empty() {
                status.push_str(&format!(", DoT reset to default on {}", join(&reset)));
            }
            return Ok(status);
        };

        if results.len() > 1 {
            for (interface, kept, removal) in results {
                let entry = match (removal, kept) {
                    (Removal::Done, Kept::Mode) => format!("DoT reset to default on {interface}"),
                    (Removal::Done, _) => describe(ssid, removal, interface),
                    (removal, _) => format!("Error: {}", describe(ssid, removal, interface)),
                };
                let entry = BackendEvent::Log(format!("[Profile] {entry}"));
                let _ = self.events.send(entry).await;
            }
        }
        if others.is_empty() {
            let failure = describe(ssid, first, interface);
            return Err(format!("{failure}. Network forgotten"));
        }

        // Begins with what a narrow footer must not cut off.
        let applies = names(&|_, removal| matches!(removal, Removal::StillApplies(_)));
        let unsure =
            names(&|_, removal| matches!(removal, Removal::Unconfirmed(_) | Removal::Problem(_)));
        let failure = match (&applies[..], &unsure[..]) {
            ([], unsure) => format!("Not certain if removed on {}", join(unsure)),
            (applies, []) => format!("Still applies on {}", join(applies)),
            (applies, unsure) => format!(
                "Still applies on {}, not certain on {}",
                join(applies),
                join(unsure)
            ),
        };
        let has_one_reason = others.iter().all(|(.., other)| other == first);
        Err(match first {
            Removal::StillApplies(error)
            | Removal::Unconfirmed(error)
            | Removal::Problem(error)
                if has_one_reason =>
            {
                format!("{failure}: profile of {ssid}. {error}. Network forgotten")
            }
            _ => format!("{failure}: profile of {ssid}. Network forgotten. The log says why"),
        })
    }
}

/// What came of removing the profile of `ssid` on `interface`.
fn describe(ssid: &str, removal: &Removal, interface: &str) -> String {
    match removal {
        Removal::Done => format!("Profile of {ssid} removed on {interface}"),
        Removal::StillApplies(error) => {
            format!("Profile of {ssid} still applies on {interface}: {error}")
        }
        Removal::Unconfirmed(error) => {
            format!("Not confirmed that the profile of {ssid} was removed on {interface}: {error}")
        }
        Removal::Problem(error) => {
            format!("Problem with removing the profile of {ssid} on {interface}: {error}")
        }
    }
}

/// `a`, `a and b` or `a, b and c`.
fn join(names: &[&str]) -> String {
    match names {
        [first @ .., second_last, last] => {
            let first: String = first.iter().map(|name| format!("{name}, ")).collect();
            format!("{first}{second_last} and {last}")
        }
        names => names.concat(),
    }
}
