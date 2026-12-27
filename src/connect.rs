//! Connects to a Wi-Fi network and disconnects from it, together with its profile.
//!
//! A profile that has changed is first put into use, then checked, and then the user is asked
//! to keep it. Whatever else happens, it is undone. Nothing here says that a setting is in use
//! before networkd and resolved have confirmed it.
//!
//! Who can apply a profile depends on the link, see [`Manager`].

use std::{
    io,
    pin::pin,
    time::{Duration, Instant},
};

use netui_helper::{DnsOverTlsMode, Link, Profile, store};
use tokio::{fs, sync::mpsc, time::sleep};

use crate::{
    app::{App, BackendEvent, KeepQuestion, WantedProfile},
    backend::{
        BackendError, Passphrase, WifiNetwork,
        bus::{Bus, Cancel},
        disconnect_network,
        helper::{NotApplied, Trial},
        initiate_connection,
        kept::KeptMode,
        networkd::LinkReader,
        profile::{confirm, doubt_about_lookups, doubt_now, require_in_use},
        require_profile_support,
        resolved::{ChangedAdapters, DnsLink, LinkMode, ModeChange, ServerMemory, require_mode},
        unkept::{ModeTrial, UnkeptModes, forget_leftover, leftovers},
    },
    secret::Secret,
};

/// Without `password`, the user is asked for it if iwd wants one.
pub fn start_connection(app: &mut App, network: WifiNetwork, password: Option<Secret>) {
    let wanted = app.wanted_profile(&network);
    let Some(mut cancel) = app.begin_backend_action() else {
        return;
    };
    let (bus, events) = (app.bus(), app.backend_event_sender());
    let (changed, unkept) = (app.changed_adapters(), app.unkept_modes());
    let adapter = network.objects.adapter.clone();
    let passphrase = match password {
        Some(password) => Passphrase::Typed(password),
        None => Passphrase::Ask(events.clone()),
    };

    let task = tokio::spawn(async move {
        let wanted = match wanted {
            Ok(wanted) => wanted,
            Err(error) => return complete(&events, Err(format!("Not connected: {error}"))).await,
        };
        let mut connection = Connection {
            bus,
            events,
            changed,
            unkept,
            network,
            wanted,
        };
        let mut doubt = None;
        if connection.wanted.may_replace {
            match cancel.before(connection.has_other_settings()).await {
                Ok(has_others) => connection.wanted.is_changed = has_others,
                Err(BackendError::Canceled) => {
                    return complete(&connection.events, Ok(connection.canceled())).await;
                }
                Err(error) => {
                    doubt = Some(format!(
                        "Not confirmed that the default settings are in use: {error}"
                    ));
                }
            }
        }
        if connection.wanted.is_changed || connection.wanted.profile != Profile::default() {
            let result = connection
                .connect_with_profile(passphrase, &mut cancel)
                .await;
            complete(&connection.events, result).await;
        } else {
            connection.connect(passphrase, doubt, &mut cancel).await;
        }
    });
    app.replace_adapter_task(adapter, task.abort_handle());
}

pub fn start_disconnection(app: &mut App, network: WifiNetwork) {
    let Some(mut cancel) = app.begin_backend_action() else {
        return;
    };
    let (bus, events) = (app.bus(), app.backend_event_sender());
    let changed = app.changed_adapters();
    let adapter = network.objects.adapter.clone();

    let task = tokio::spawn(async move {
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
        complete(&events, result).await;
        if disconnected && must_reset {
            reset_dns_policy(&bus, &changed, &events, &network, &outcome).await;
        }
    });
    app.replace_adapter_task(adapter, task.abort_handle());
}

/// Undoes what an earlier netui had on trial when it crashed or was killed. To be called before
/// anything else can change the links.
pub fn undo_leftovers(app: &mut App) {
    let bus = app.bus();
    let leftovers = leftovers(&bus);
    if leftovers.is_empty() {
        return;
    }
    let Some(mut cancel) = app.begin_backend_action() else {
        return;
    };
    let events = app.backend_event_sender();

    tokio::spawn(async move {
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
        complete(&events, if is_undone { Ok(text) } else { Err(text) }).await;
    });
}

/// Ends the action. Nothing may be on trial any more, because the next one can start now.
async fn complete(events: &mpsc::Sender<BackendEvent>, result: Result<String, String>) {
    let _ = events.send(BackendEvent::ActionCompleted(result)).await;
}

/// Whether the adapter of `network` has a mode that this netui or an earlier one has set, or may
/// have. An earlier one leaves only what the user has kept.
async fn has_mode_of_netui(bus: &Bus, changed: &ChangedAdapters, network: &WifiNetwork) -> bool {
    changed.contains(&network.objects.adapter)
        // If netui cannot tell, it has to try, and to say so if that fails.
        || !matches!(KeptMode::find(bus, &network.objects.interface).await, Ok(None))
}

/// The status while the mode is being set. It begins with what is missing, because narrow
/// footers cut off the rest, and "Connected" alone would hide it.
fn dns_pending_message(outcome: &str) -> String {
    format!("DoT pending. {outcome}")
}

/// Takes back the mode that netui has set for another network, after an action that ended with
/// `outcome`.
async fn reset_dns_policy(
    bus: &Bus,
    changed: &ChangedAdapters,
    events: &mpsc::Sender<BackendEvent>,
    network: &WifiNetwork,
    outcome: &str,
) {
    let mode = DnsOverTlsMode::Default;
    let reset = async {
        let change = ModeChange::prepare(bus, changed, network, mode).await?;
        change.send(false).await
    };
    let result = match reset.await {
        Ok(()) => {
            forget_leftover(bus, &network.objects.interface);
            Ok(format!(
                "{outcome}, DoT reset to default on {}",
                network.objects.interface
            ))
        }
        Err(error) => Err(format!("{}. {outcome}", mode_not_set(mode, &error))),
    };
    let pending = dns_pending_message(outcome);
    let _ = events
        .send(BackendEvent::DnsOverTlsSet { pending, result })
        .await;
}

fn mode_not_set(mode: DnsOverTlsMode, error: &BackendError) -> String {
    if error.is_unconfirmed() {
        return format!("DoT not confirmed: {error}");
    }
    let change = match mode {
        DnsOverTlsMode::Default => "reset to default",
        DnsOverTlsMode::Off => "turned off",
        DnsOverTlsMode::Strict => "set to strict",
    };
    format!("DoT not {change}: {error}")
}

/// What `profile` sets, for messages.
fn describe(profile: &Profile) -> String {
    let mut settings = Vec::new();
    if let Some(address) = profile.address {
        settings.push(format!(
            "{}/{} via {}",
            address.address(),
            address.prefix(),
            address.gateway()
        ));
    }
    let servers = profile.dns_servers.as_slice().iter();
    let servers: Vec<_> = servers.map(ToString::to_string).collect();
    if !servers.is_empty() {
        settings.push(format!("DNS {}", servers.join(" and ")));
    }
    match profile.dns_over_tls {
        DnsOverTlsMode::Default => {}
        DnsOverTlsMode::Off => settings.push("DoT off".into()),
        DnsOverTlsMode::Strict => settings.push("DoT strict".into()),
    }
    if settings.is_empty() {
        settings.push("the default settings".into());
    }
    settings.join(", ")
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

enum Answer {
    Keep,
    Undo,
    TimeOver,
}

/// Why a profile does not stay.
enum Undone {
    ByUser,
    NobodyAnswered,
    NotInUse(BackendError),
}

/// One attempt to connect. The results are what [`BackendEvent::ActionCompleted`] says.
struct Connection {
    bus: Bus,
    events: mpsc::Sender<BackendEvent>,
    changed: ChangedAdapters,
    unkept: UnkeptModes,
    network: WifiNetwork,
    wanted: WantedProfile,
}

impl Connection {
    fn interface(&self) -> &str {
        &self.network.objects.interface
    }

    fn connected(&self) -> String {
        format!("Connected to {}", self.network.ssid)
    }

    fn canceled(&self) -> String {
        format!("Connection to {} canceled", self.network.ssid)
    }

    async fn send(&self, event: BackendEvent) {
        let _ = self.events.send(event).await;
    }

    async fn progress(&self, text: impl Into<String>) {
        self.send(BackendEvent::ActionProgress(text.into())).await;
    }

    async fn join(&self, passphrase: Passphrase, cancel: &mut Cancel) -> Result<(), BackendError> {
        initiate_connection(&self.bus, &self.network, passphrase, cancel).await
    }

    /// Whether the link would use something else than the default settings for the network. The
    /// user has saved those, but netui does not know what was kept before it was started.
    async fn has_other_settings(&self) -> Result<bool, BackendError> {
        // Without a valid name, there cannot be a file.
        if let Ok(link) = self.link() {
            let directory = self.bus.network_files().netui;
            // Everyone may look at this. Not at what it leads to, which can be missing.
            match fs::symlink_metadata(directory.join(store::file_name(&link))).await {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(BackendError::Operation(format!(
                        "cannot look for a kept profile: {error}"
                    )));
                }
            }
        }

        let networkd = LinkReader::open(&self.bus, self.interface()).await?;
        match networkd.read().await {
            // The mode is that of the user's own file.
            Ok(setup) if setup.file.is_some() => return Ok(false),
            Ok(_) => {}
            Err(error) if error.is_service_unavailable() => {}
            Err(error) => return Err(error),
        }
        let has_other_mode = async {
            if let Some(kept) = KeptMode::find(&self.bus, self.interface()).await? {
                // That of another network is reset in any case.
                return Ok(kept.ssid == self.network.ssid_bytes);
            }
            if self.changed.contains(&self.network.objects.adapter) {
                return Ok(false);
            }
            let link = DnsLink::open(&self.bus, self.interface()).await?;
            Ok(link.own_mode().await? != LinkMode::UNSET)
        };
        match has_other_mode.await {
            Err(BackendError::ServiceUnavailable { .. }) => Ok(false),
            result => result,
        }
    }

    /// Without a profile. `doubt` is why the network may have one after all. Also ends the
    /// action.
    async fn connect(&self, passphrase: Passphrase, doubt: Option<String>, cancel: &mut Cancel) {
        let result = self.join(passphrase, cancel).await;
        let is_connected = result.is_ok();
        let mut outcome = self.connected();
        if let Some(other) = &self.wanted.elsewhere {
            outcome.push_str(&format!(" without the profile that is only for {other}"));
        }
        // Or the mode of another network would go on applying to this one.
        let must_reset =
            is_connected && has_mode_of_netui(&self.bus, &self.changed, &self.network).await;
        let result = match (result, doubt) {
            (Ok(()), Some(doubt)) => Err(format!("{doubt}. {outcome}")),
            (Ok(()), None) if must_reset => Ok(dns_pending_message(&outcome)),
            (Ok(()), None) => Ok(outcome.clone()),
            (Err(BackendError::Canceled), _) => Ok(self.canceled()),
            (Err(error), _) => Err(error.to_string()),
        };
        complete(&self.events, result).await;
        if must_reset {
            let Self { bus, changed, .. } = self;
            reset_dns_policy(bus, changed, &self.events, &self.network, &outcome).await;
        }
    }

    async fn connect_with_profile(
        &self,
        passphrase: Passphrase,
        cancel: &mut Cancel,
    ) -> Result<String, String> {
        let mut trial = None;
        // Only for a profile that the user has not asked for.
        let mut not_applied = None;
        let manager = match cancel.before(self.prepare()).await {
            Ok(manager) => Some(manager),
            Err(BackendError::Canceled) => return Ok(self.canceled()),
            Err(error) if self.wanted.is_chosen => return Err(format!("Not connected: {error}")),
            Err(error) => {
                not_applied = Some(cannot_apply(error));
                None
            }
        };
        if manager == Some(Manager::Networkd) && self.wanted.is_changed {
            match self.apply(cancel).await {
                Ok(started) => trial = Some(started),
                Err(failure) if self.must_not_connect_after(&failure) => {
                    return self.not_applied("Not connected", failure);
                }
                Err(failure) => not_applied = Some(failure),
            }
        }

        let is_strict = self.wanted.profile.dns_over_tls == DnsOverTlsMode::Strict;
        let mut memory = if is_strict {
            ServerMemory::read(&self.bus, self.interface()).await
        } else {
            ServerMemory::Empty
        };
        self.progress(format!("Connecting to {}...", self.network.ssid))
            .await;
        let joined = memory.watch_during(self.join(passphrase, cancel)).await;
        if let Err(error) = joined {
            let undone = match trial {
                Some(trial) => trial.revert().await,
                None => Ok(()),
            };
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
            return self.not_applied(&self.connected(), failure);
        }

        let is_managed = match manager {
            Some(Manager::Networkd) => true,
            Some(Manager::Resolved) | None => false,
            Some(Manager::KnownAfterJoining) => match cancel.before(self.is_managed_now()).await {
                Ok(is_managed) => is_managed,
                Err(error) if self.wanted.is_chosen || matches!(error, BackendError::Canceled) => {
                    return self.leave_again(cannot_apply(error)).await;
                }
                Err(error) => return self.not_applied(&self.connected(), cannot_apply(error)),
            },
        };
        if !is_managed {
            if self.sets_ip() {
                return self.leave_again(cannot_apply(self.unmanaged())).await;
            }
            return self.use_resolved(cancel).await;
        }
        if manager == Some(Manager::KnownAfterJoining) && self.wanted.is_changed {
            match self.apply(cancel).await {
                Ok(started) => trial = Some(started),
                Err(failure) if self.must_not_connect_after(&failure) => {
                    return self.leave_again(failure).await;
                }
                Err(failure) => return self.not_applied(&self.connected(), failure),
            }
            // The helper has made resolved start over, because the link was already up.
            memory = ServerMemory::Empty;
        }
        self.use_networkd(trial, &memory, cancel).await
    }

    /// Finds out who can apply the profile. Fails if that is nobody, before anything has
    /// changed and before anyone is asked for a password.
    async fn prepare(&self) -> Result<Manager, BackendError> {
        require_profile_support(&self.bus, self.sets_ip()).await?;

        let networkd = LinkReader::open(&self.bus, self.interface()).await?;
        let is_managed = match networkd.read().await {
            Ok(setup) => {
                let files = self.bus.network_files();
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
        } else if self.sets_ip() {
            Err(self.unmanaged())
        } else {
            Ok(Manager::Resolved)
        }
    }

    /// Whether the profile has more than the DNS-over-TLS mode.
    fn sets_ip(&self) -> bool {
        let profile = &self.wanted.profile;
        profile.address.is_some() || !profile.dns_servers.as_slice().is_empty()
    }

    fn unmanaged(&self) -> BackendError {
        BackendError::Unmanaged {
            interface: self.interface().into(),
        }
    }

    async fn is_managed_now(&self) -> Result<bool, BackendError> {
        let networkd = LinkReader::open(&self.bus, self.interface()).await?;
        let patience = self.bus.timeouts.call;
        networkd.is_managed_on(&self.network.ssid, patience).await
    }

    fn link(&self) -> Result<Link, BackendError> {
        Ok(self.wanted.target.link()?)
    }

    async fn apply(&self, cancel: &mut Cancel) -> Result<Trial, NotApplied> {
        self.progress(format!("Applying the profile of {}...", self.network.ssid))
            .await;
        let link = self.link().map_err(cannot_apply)?;
        let profile = &self.wanted.profile;
        Trial::start(&self.bus, &link, profile, &self.events, cancel).await
    }

    /// Without the settings that the user asked for, a connection could do harm. For example,
    /// it would send DNS queries without encryption.
    fn must_not_connect_after(&self, failure: &NotApplied) -> bool {
        self.wanted.is_chosen
            || matches!(failure.reason, BackendError::Canceled)
            // Then it is not known what the connection would use.
            || failure.undone.is_err()
    }

    /// `state` says whether netui is connected.
    fn not_applied(&self, state: &str, failure: NotApplied) -> Result<String, String> {
        let NotApplied { reason, undone } = failure;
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
    async fn leave_again(&self, failure: NotApplied) -> Result<String, String> {
        let left = disconnect_network(&self.bus, &self.network, &mut Cancel::never()).await;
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

    /// On a link that networkd manages, after joining. Without `trial`, the profile is one that
    /// was kept before.
    async fn use_networkd(
        &self,
        trial: Option<Trial>,
        memory: &ServerMemory,
        cancel: &mut Cancel,
    ) -> Result<String, String> {
        let connected = self.connected();
        self.progress(format!("Checking the profile. {connected}"))
            .await;
        let check = async {
            let link = self.link()?;
            let profile = &self.wanted.profile;
            confirm(&self.bus, &link, profile, memory).await
        };
        let checked = cancel.before(check).await;

        let Some(trial) = trial else {
            return match checked {
                Ok(doubts) => self.in_use(&doubts, "in use"),
                Err(BackendError::Canceled) => {
                    Err(format!("Stopped checking the profile. {connected}"))
                }
                Err(error) => {
                    // So that it is applied again next time.
                    self.remember(None).await;
                    Err(format!("Profile not in use: {error}. {connected}"))
                }
            };
        };
        let answer = match &checked {
            Ok(doubts) => self.ask(doubts, cancel).await,
            Err(_) => Answer::Undo,
        };
        let reason = match (checked, answer) {
            (Ok(doubts), Answer::Keep) => return self.keep(trial, &doubts).await,
            (Ok(_), Answer::Undo) | (Err(BackendError::Canceled), _) => Undone::ByUser,
            (Ok(_), Answer::TimeOver) => Undone::NobodyAnswered,
            (Err(error), _) => Undone::NotInUse(error),
        };
        self.undone(trial.revert().await, reason)
    }

    async fn keep(&self, trial: Trial, doubts: &[String]) -> Result<String, String> {
        let connected = self.connected();
        match trial.keep().await {
            Ok(()) => {
                self.remember(Some(self.wanted.profile.clone())).await;
                // The user has taken time to answer. A connection that has dropped since is no
                // reason to undo what they want to keep, but the status must not say that it is
                // in use.
                let checked = async {
                    let profile = &self.wanted.profile;
                    let mut doubts = doubts.to_vec();
                    if doubts.is_empty() {
                        doubts.extend(doubt_now(&self.bus, self.interface(), profile).await);
                    }
                    require_in_use(&self.bus, &self.link()?, profile).await?;
                    Ok(doubts)
                };
                match checked.await {
                    Ok(doubts) => self.in_use(&doubts, "kept"),
                    Err::<_, BackendError>(error) => Err(format!(
                        "Profile kept, but not in use: {error}. {connected}"
                    )),
                }
            }
            Err(error) if error.is_unconfirmed() => {
                self.remember(None).await;
                Err(format!(
                    "Not confirmed that the profile was kept: {error}. {connected}"
                ))
            }
            // The helper undoes it.
            Err(error) => Err(format!("Profile not kept: {error}. {connected}")),
        }
    }

    /// The status for a profile that was confirmed just now.
    fn in_use(&self, doubts: &[String], state: &str) -> Result<String, String> {
        let connected = self.connected();
        if doubts.is_empty() {
            let settings = describe(&self.wanted.profile);
            let interface = self.interface();
            Ok(format!("{connected}, {settings} {state} on {interface}"))
        } else {
            Err(format!(
                "{}. {connected}, profile {state}",
                doubts.join(". ")
            ))
        }
    }

    /// The status after going back to the settings before. `result` is how that went.
    fn undone(&self, result: Result<(), BackendError>, reason: Undone) -> Result<String, String> {
        let connected = self.connected();
        if let Err(error) = result {
            return Err(format!("{}. {connected}", undo_failed(&error)));
        }
        match reason {
            Undone::ByUser => Ok(format!("Profile undone. {connected}")),
            Undone::NobodyAnswered => Err(format!(
                "Profile undone, nobody kept it within {} s. {connected}",
                self.bus.timeouts.keep.as_secs()
            )),
            Undone::NotInUse(error) => Err(format!("Profile undone: {error}. {connected}")),
        }
    }

    /// Asks the user to keep the profile.
    async fn ask(&self, doubts: &[String], cancel: &mut Cancel) -> Answer {
        let limit: Duration = self.bus.timeouts.keep;
        let (answer, mut answers) = mpsc::channel(1);
        let question = KeepQuestion {
            ssid: self.network.ssid.clone(),
            interface: self.interface().into(),
            settings: describe(&self.wanted.profile),
            doubts: doubts.to_vec(),
            until: Instant::now() + limit,
        };
        self.send(BackendEvent::KeepProfile { question, answer })
            .await;
        tokio::select! {
            biased;
            // Nothing comes if the question is closed without an answer.
            answer = answers.recv() => match answer {
                Some(true) => Answer::Keep,
                Some(false) | None => Answer::Undo,
            },
            () = cancel.requested() => Answer::Undo,
            () = sleep(limit) => Answer::TimeOver,
        }
    }

    async fn remember(&self, profile: Option<Profile>) {
        let target = self.wanted.target.clone();
        self.send(BackendEvent::ProfileKept { target, profile })
            .await;
    }

    /// On a link that networkd does not manage, after joining. resolved takes the mode, but
    /// does not undo it by itself, so that is up to netui, see [`ModeTrial`].
    async fn use_resolved(&self, cancel: &mut Cancel) -> Result<String, String> {
        let connected = self.connected();
        let Self {
            bus,
            changed,
            unkept,
            network,
            wanted,
            ..
        } = self;
        let mode = wanted.profile.dns_over_tls;
        self.progress(dns_pending_message(&connected)).await;

        // Until the mode is sent, there is nothing to wait for if the user cancels.
        let trial = if wanted.is_changed {
            let kept = wanted.kept.as_ref();
            let kept = kept.map_or(DnsOverTlsMode::Default, |kept| kept.dns_over_tls);
            let begin = ModeTrial::begin(bus, unkept, changed, network, kept, mode);
            match cancel.before(begin).await {
                Ok(trial) => Some(trial),
                Err(error) => return self.not_sent(error, cancel).await,
            }
        } else {
            None
        };
        let prepare = ModeChange::prepare(bus, changed, network, mode);
        let change = match cancel.before(prepare).await {
            Ok(change) if !cancel.is_requested() => change,
            result => {
                if let Some(trial) = trial {
                    trial.discard();
                }
                let error = result.err().unwrap_or(BackendError::Canceled);
                return self.not_sent(error, cancel).await;
            }
        };
        // It is sent as soon as this is polled.
        let mut setting = pin!(change.send(trial.is_none()));
        let mut is_canceled = false;
        let set = tokio::select! {
            biased;
            set = &mut setting => set,
            () = cancel.requested() => {
                if trial.is_none() {
                    return Err(format!(
                        "DoT not confirmed: canceled while it was being set. {connected}"
                    ));
                }
                // The call cannot be taken back, and a password would still make it count. So
                // it has to end before the mode can be undone.
                is_canceled = true;
                self.progress(format!("Canceling. Close any question for a password. {connected}"))
                    .await;
                setting.await
            }
        };
        // Without an answer, polkit may still be asking.
        let is_answered = !set.as_ref().is_err_and(BackendError::is_timeout);
        if let Some(trial) = &trial
            && is_answered
        {
            trial.answered();
        }
        let mut doubts = match set {
            Ok(()) => Vec::new(),
            // It has accepted the mode.
            Err(BackendError::UnconfirmedDnsOverTls(reason)) => {
                vec![format!("DoT not confirmed: {reason}")]
            }
            Err(error) => {
                let failure = mode_not_set(mode, &error);
                let may_be_set = error.is_unconfirmed()
                    || matches!(error, BackendError::OtherDnsOverTlsMode { .. });
                match trial {
                    Some(trial) if may_be_set => {
                        if let Err(error) = trial.undo().await {
                            return Err(format!("{failure}. {}. {connected}", undo_failed(&error)));
                        }
                    }
                    Some(trial) => trial.discard(),
                    None => {}
                }
                return Err(format!("{failure}. {connected}"));
            }
        };
        let trial = match trial {
            Some(trial) if is_canceled => {
                return self.undone(trial.undo().await, Undone::ByUser);
            }
            trial => trial,
        };
        if mode == DnsOverTlsMode::Off {
            let patience = bus.timeouts.call;
            let doubt = doubt_about_lookups(bus, self.interface(), &wanted.profile, patience);
            doubts.extend(doubt.await);
        }
        let Some(trial) = trial else {
            forget_leftover(bus, self.interface());
            // The checks can have taken a while.
            return match require_mode(bus, self.interface(), mode).await {
                Ok(()) => self.in_use(&doubts, "in use"),
                Err(error) => Err(format!("{}. {connected}", mode_not_set(mode, &error))),
            };
        };

        // The risk is over once the question is answered.
        let asked = [&doubts[..], trial.risk.as_slice()].concat();
        let reason = match self.ask(&asked, cancel).await {
            Answer::Keep => {
                if doubts.is_empty() {
                    doubts.extend(doubt_now(bus, self.interface(), &wanted.profile).await);
                }
                // Last, because the mode can be gone since the question was asked.
                match trial.require_in_use().await {
                    Ok(()) => {
                        let Some(written) = trial.keep() else {
                            return Err(format!("Profile not kept: netui is ending. {connected}"));
                        };
                        if let Err(error) = written {
                            self.send(BackendEvent::Log(format!(
                                "[DNS] After a restart, netui will not reset the DoT mode of {} \
                                 for other networks: {error}",
                                self.interface()
                            )))
                            .await;
                        }
                        self.remember(Some(wanted.profile.clone())).await;
                        return self.in_use(&doubts, "kept");
                    }
                    Err(error) => Undone::NotInUse(error),
                }
            }
            Answer::Undo => Undone::ByUser,
            Answer::TimeOver => Undone::NobodyAnswered,
        };
        self.undone(trial.undo().await, reason)
    }

    /// The mode was not sent to resolved because of `error`, so the link has the one it had.
    async fn not_sent(&self, error: BackendError, cancel: &Cancel) -> Result<String, String> {
        let is_canceled = matches!(error, BackendError::Canceled) && cancel.is_requested();
        if is_canceled && !self.unkept.is_closed() {
            return self.leave_again(cannot_apply(error)).await;
        }
        // Quitting is no reason to disconnect.
        let failure = mode_not_set(self.wanted.profile.dns_over_tls, &error);
        Err(format!("{failure}. {}", self.connected()))
    }
}

/// Nothing was changed yet.
fn cannot_apply(reason: BackendError) -> NotApplied {
    NotApplied {
        reason,
        undone: Ok(()),
    }
}

fn undo_failed(error: &BackendError) -> String {
    match error {
        // It says itself what is left of the profile.
        BackendError::Helper(message) => format!("Problem with undoing the profile: {message}"),
        error => format!("Not confirmed that the profile was undone: {error}"),
    }
}
