//! Puts the profile of a link into use, checks it, and has the user keep it.
//!
//! A profile that has changed is on trial until the user keeps it. Whatever else happens, it is
//! undone. Nothing here says that a setting is in use before networkd and resolved have confirmed
//! it.
//!
//! Nothing here joins or leaves a network either. If a profile could not be tried, it is up to
//! the caller what happens to the connection.

use std::{
    io,
    pin::pin,
    time::{Duration, Instant},
};

use netui_helper::{DnsOverTlsMode, Link, Profile, store};
use tokio::{fs, sync::mpsc, task::AbortHandle, time::sleep};

use crate::{
    app::{App, BackendEvent, ConfigTarget, KeepQuestion, WantedProfile},
    backend::{
        BackendError, WifiNetwork,
        bus::{Bus, Cancel},
        helper::{NotApplied, Trial},
        is_on_another_network,
        kept::KeptMode,
        networkd::LinkReader,
        profile::{confirm, doubt_about_lookups, doubt_now, require_in_use},
        require_connection, require_profile_support,
        resolved::{ChangedAdapters, DnsLink, LinkMode, ModeChange, ServerMemory, require_mode},
        unkept::{ModeTrial, UnkeptModes, forget_leftover},
    },
};

/// How often to look whether something has changed.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How an action ended, see [`BackendEvent::ActionCompleted`].
pub type Status = Result<String, String>;

/// Applies the profile that the user has just saved, on a link that uses it at once.
pub fn start_applying(app: &mut App) {
    let Some(wanted) = app.profile_to_apply() else {
        return;
    };
    let Some(mut cancel) = app.begin_backend_action() else {
        return;
    };
    let (changed, unkept) = (app.changed_adapters(), app.unkept_modes());
    let connected = wanted.connected.as_ref();
    let earlier = connected.and_then(|network| app.adapter_task(&network.objects.adapter));
    let mut applier = Applier {
        bus: app.bus(),
        events: app.backend_event_sender(),
        outcome: subject(&wanted.target),
        joined: None,
        wanted,
    };
    tokio::spawn(async move {
        let status = applier
            .apply_saved(earlier, &changed, &unkept, &mut cancel)
            .await;
        applier.send(BackendEvent::ActionCompleted(status)).await;
    });
}

/// The status while the mode is being set. It begins with what is missing, because narrow
/// footers cut off the rest, and "Connected" alone would hide it.
pub fn dns_pending_message(outcome: &str) -> String {
    format!("DoT pending. {outcome}")
}

pub fn mode_not_set(mode: DnsOverTlsMode, error: &BackendError) -> String {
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

/// Nothing was changed yet.
pub fn cannot_apply(reason: BackendError) -> NotApplied {
    NotApplied {
        reason,
        undone: Ok(()),
        has_helper_failed: false,
    }
}

pub fn undo_failed(error: &BackendError) -> String {
    match error {
        // It says itself what is left of the profile.
        BackendError::Helper(message) => format!("Problem with undoing the profile: {message}"),
        error => format!("Not confirmed that the profile was undone: {error}"),
    }
}

/// What a status is about, without saying whether it is connected.
fn subject(target: &ConfigTarget) -> String {
    let name = target.display_name();
    match target {
        ConfigTarget::Ethernet { .. } => format!("Ethernet {name}"),
        ConfigTarget::Wifi { .. } => format!("Wi-Fi {name}"),
    }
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

/// The reasons to doubt a mode that resolved has accepted. Fails if it has not.
fn accepted(set: Result<(), BackendError>) -> Result<Vec<String>, BackendError> {
    match set {
        Ok(()) => Ok(Vec::new()),
        Err(BackendError::UnconfirmedDnsOverTls(reason)) => {
            Ok(vec![format!("DoT not confirmed: {reason}")])
        }
        Err(error) => Err(error),
    }
}

/// Waits until `task` has reset the mode of another network, after its action has ended. That one
/// must neither replace what comes next nor get lost.
async fn finished(task: Option<AbortHandle>) -> Result<(), BackendError> {
    while task.as_ref().is_some_and(|task| !task.is_finished()) {
        sleep(POLL_INTERVAL).await;
    }
    Ok(())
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

/// Applies one profile to its link, as part of an action.
pub struct Applier {
    pub bus: Bus,
    pub events: mpsc::Sender<BackendEvent>,
    pub wanted: WantedProfile,
    /// What the action has achieved whatever becomes of the profile. It ends every status, unless
    /// [`Self::require_connection`] fails. For a profile that is applied at once, that is nothing,
    /// and this only says what it is about.
    pub outcome: String,
    /// The network that netui has joined, on a link that networkd does not manage. `None` on the
    /// others: networkd uses a profile only for its own network, so it does not matter there if
    /// the adapter moves to another one.
    pub joined: Option<WifiNetwork>,
}

impl Applier {
    /// Fails if networkd could not match the names literally. There cannot be a profile then.
    pub fn link(&self) -> Result<Link, BackendError> {
        Ok(self.wanted.target.link()?)
    }

    /// Whether the profile has more than the DNS-over-TLS mode.
    pub fn sets_ip(&self) -> bool {
        let profile = &self.wanted.profile;
        profile.address.is_some() || !profile.dns_servers.as_slice().is_empty()
    }

    async fn send(&self, event: BackendEvent) {
        let _ = self.events.send(event).await;
    }

    pub async fn progress(&self, text: impl Into<String>) {
        self.send(BackendEvent::ActionProgress(text.into())).await;
    }

    /// Whether there is a profile for the link, kept or not. netui may not know of it, because it
    /// was kept before netui was started.
    pub async fn has_profile(&self) -> Result<bool, BackendError> {
        // Without a valid name, there cannot be a file.
        let Ok(link) = self.link() else {
            return Ok(false);
        };
        let directory = self.bus.network_files().netui;
        // Everyone may look at this. Not at what it leads to, which can be missing.
        match fs::symlink_metadata(directory.join(store::file_name(&link))).await {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(BackendError::Operation(format!(
                "cannot look for a kept profile: {error}"
            ))),
        }
    }

    // -----------------------------------------------------------------------
    // At once
    // -----------------------------------------------------------------------

    /// Applies the profile to an Ethernet link or for the network that is connected, and has the
    /// user keep it. One that was kept before is only checked. `earlier` is what is left of the
    /// last connection or disconnection on the adapter.
    async fn apply_saved(
        &mut self,
        earlier: Option<AbortHandle>,
        changed: &ChangedAdapters,
        unkept: &UnkeptModes,
        cancel: &mut Cancel,
    ) -> Status {
        let name = self.wanted.target.display_name().into_owned();
        let is_managed = async {
            finished(earlier).await?;
            self.is_managed().await
        };
        let is_managed = match cancel.before(is_managed).await {
            Ok(is_managed) => is_managed,
            Err(error) => return self.not_applied(cannot_apply(error)).await,
        };
        if self.wanted.may_replace {
            match cancel.before(self.has_other_settings(is_managed)).await {
                Ok(true) => self.wanted.is_changed = true,
                Ok(false) => return Ok(format!("Nothing to change, {name} has no profile")),
                Err(error) => return self.not_applied(cannot_apply(error)).await,
            }
        }
        if let Some(network) = &self.wanted.connected
            && !is_managed
        {
            if !self.wanted.is_changed {
                return self.check_kept_mode(cancel).await;
            }
            return match self.use_resolved(network, changed, unkept, cancel).await {
                Ok(status) => status,
                Err(error) => self.not_applied(cannot_apply(error)).await,
            };
        }

        // It can have changed since the profile was saved. After this, the profile counts only
        // for its own network, wherever the adapter is.
        if let Err(error) = cancel.before(self.require_connection()).await {
            return self.not_applied(cannot_apply(error)).await;
        }
        if self.wanted.is_changed {
            return match self.apply(cancel).await {
                // The helper has made resolved start over.
                Ok(trial) => {
                    self.use_networkd(Some(trial), &ServerMemory::Empty, cancel)
                        .await
                }
                Err(failure) => self.not_applied(failure).await,
            };
        }
        let memory = if self.wanted.profile.dns_over_tls == DnsOverTlsMode::Strict {
            ServerMemory::read(&self.bus, self.wanted.target.interface()).await
        } else {
            ServerMemory::Empty
        };
        self.use_networkd(None, &memory, cancel).await
    }

    /// Whether networkd manages the link. If not, only the mode can be set, through resolved, and
    /// only on Wi-Fi, see [`BackendError::UnmanagedEthernet`]. Fails if nobody can apply the
    /// profile.
    async fn is_managed(&self) -> Result<bool, BackendError> {
        self.require_connection().await?;
        let is_wifi = self.wanted.connected.is_some();
        if is_wifi {
            require_profile_support(&self.bus, self.sets_ip()).await?;
        }

        let interface = self.wanted.target.interface();
        let networkd = LinkReader::open(&self.bus, interface).await?;
        let is_managed = match networkd.read().await {
            Ok(setup) => setup.file.is_some(),
            // It is not running.
            Err(error) if is_wifi && error.is_service_unavailable() => false,
            Err(error) => return Err(error),
        };
        let interface = interface.into();
        match is_managed {
            false if !is_wifi => Err(BackendError::UnmanagedEthernet { interface }),
            false if self.sets_ip() => Err(BackendError::Unmanaged { interface }),
            is_managed => Ok(is_managed),
        }
    }

    /// Whether the link may use something else than the default settings. The user has saved
    /// those, but netui does not know what was kept before it was started.
    async fn has_other_settings(&self, is_managed: bool) -> Result<bool, BackendError> {
        if self.has_profile().await? {
            return Ok(true);
        }
        let ConfigTarget::Wifi { interface, ssid } = &self.wanted.target else {
            return Ok(false);
        };
        if is_managed {
            // The mode is that of the user's own file.
            return Ok(false);
        }
        let has_other_mode = async {
            let kept = KeptMode::find(&self.bus, interface).await?;
            if kept.is_some_and(|kept| kept.ssid == *ssid) {
                return Ok(true);
            }
            let link = DnsLink::open(&self.bus, interface).await?;
            Ok(link.own_mode().await? != LinkMode::UNSET)
        };
        match has_other_mode.await {
            Err(BackendError::ServiceUnavailable { .. }) => Ok(false),
            result => result,
        }
    }

    /// Fails if the mode of a link that networkd does not manage would count for another network.
    ///
    /// A profile that is applied at once needs its network to be connected. After joining, only
    /// another network is a reason not to go on: if iwd does not answer or the connection has
    /// dropped, the adapter is most likely still there or soon back, and must not be without the
    /// mode then.
    pub async fn require_connection(&self) -> Result<(), BackendError> {
        if let Some(network) = &self.wanted.connected {
            return require_connection(&self.bus, network).await;
        }
        let Some(network) = &self.joined else {
            return Ok(());
        };
        let interface = &network.objects.interface;
        if is_on_another_network(&self.bus, interface, &network.ssid_bytes).await {
            return Err(BackendError::ConnectionLost {
                interface: interface.clone(),
                ssid: network.ssid.clone(),
            });
        }
        Ok(())
    }

    /// Why the profile is not in use: `error`, or that its network is not connected any more.
    async fn why_not_in_use(&self, error: BackendError) -> BackendError {
        match self.require_connection().await {
            Err(lost @ BackendError::ConnectionLost { .. }) => lost,
            _ => error,
        }
    }

    /// How a status ends if the profile is not in use. `is_undone` is whether the settings from
    /// before certainly are.
    pub async fn outcome_without_profile(&self, is_undone: bool) -> String {
        if self.require_connection().await.is_err() {
            return subject(&self.wanted.target);
        }
        let Some(network) = &self.wanted.connected else {
            return self.outcome.clone();
        };
        let settings = if is_undone {
            ", with the settings from before"
        } else {
            ""
        };
        format!("Still connected to {}{settings}", network.ssid)
    }

    /// Checks a mode that was kept before, on a link that networkd does not manage.
    async fn check_kept_mode(&self, cancel: &mut Cancel) -> Status {
        let outcome = &self.outcome;
        self.progress(format!("Checking the profile. {outcome}"))
            .await;
        let (interface, profile) = (self.wanted.target.interface(), &self.wanted.profile);
        let check = async {
            let doubt = doubt_now(&self.bus, interface, profile).await;
            require_mode(&self.bus, interface, profile.dns_over_tls).await?;
            self.require_connection().await?;
            Ok(Vec::from_iter(doubt))
        };
        self.checked(cancel.before(check).await).await
    }

    /// The status for a profile that was kept before.
    async fn checked(&self, checked: Result<Vec<String>, BackendError>) -> Status {
        let outcome = &self.outcome;
        match checked {
            Ok(doubts) => self.in_use(&doubts, "in use"),
            Err(BackendError::Canceled) => Err(format!("Stopped checking the profile. {outcome}")),
            Err(error) => {
                // So that it is applied again next time.
                self.remember(None).await;
                let error = self.why_not_in_use(error).await;
                Err(format!("Profile not in use: {error}. {outcome}"))
            }
        }
    }

    async fn not_applied(&self, failure: NotApplied) -> Status {
        let name = self.wanted.target.display_name();
        let NotApplied {
            reason,
            undone,
            has_helper_failed,
        } = failure;
        let is_undone = undone.is_ok() && !has_helper_failed;
        let state = match self.wanted.connected {
            // It may be back by now, but that is not the same connection.
            Some(_) if matches!(reason, BackendError::ConnectionLost { .. }) => {
                format!(". {}", self.outcome)
            }
            Some(_) => format!(". {}", self.outcome_without_profile(is_undone).await),
            // The name is already there.
            None => String::new(),
        };
        match (reason, undone) {
            (BackendError::Canceled, Ok(())) => {
                Ok(format!("Applying the profile of {name} canceled{state}"))
            }
            (reason, Ok(())) => Err(format!("Profile of {name} not applied: {reason}{state}")),
            (reason, Err(error)) => {
                let undo_failed = undo_failed(&error);
                Err(format!(
                    "Profile of {name} not applied: {reason}. {undo_failed}{state}"
                ))
            }
        }
    }

    // -----------------------------------------------------------------------
    // Through networkd
    // -----------------------------------------------------------------------

    /// Puts the profile on trial, on a link that networkd manages.
    pub async fn apply(&self, cancel: &mut Cancel) -> Result<Trial, NotApplied> {
        let name = self.wanted.target.display_name();
        self.progress(format!("Applying the profile of {name}..."))
            .await;
        let link = self.link().map_err(cannot_apply)?;
        let profile = &self.wanted.profile;
        let trial = Trial::start(&self.bus, &link, profile, &self.events, cancel).await;
        if let Err(failure) = &trial
            && (failure.undone.is_err() || failure.has_helper_failed)
        {
            self.forget_kept().await;
        }
        trial
    }

    /// Checks the profile on a link that networkd manages, and has the user keep it if it is on
    /// trial. Without `trial`, it is one that was kept before.
    ///
    /// `memory` is of the link before it joined the network.
    pub async fn use_networkd(
        &self,
        trial: Option<Trial>,
        memory: &ServerMemory,
        cancel: &mut Cancel,
    ) -> Status {
        let outcome = &self.outcome;
        self.progress(format!("Checking the profile. {outcome}"))
            .await;
        let check = async {
            let link = self.link()?;
            let profile = &self.wanted.profile;
            confirm(&self.bus, &link, profile, memory).await
        };
        let checked = cancel.before(check).await;

        let Some(trial) = trial else {
            return self.checked(checked).await;
        };
        let answer = match &checked {
            Ok(doubts) => self.ask(doubts, cancel).await,
            Err(_) => Answer::Undo,
        };
        let reason = match (checked, answer) {
            (Ok(doubts), Answer::Keep) => return self.keep(trial, doubts).await,
            (Ok(_), Answer::Undo) | (Err(BackendError::Canceled), _) => Undone::ByUser,
            (Ok(_), Answer::TimeOver) => Undone::NobodyAnswered,
            (Err(error), _) => Undone::NotInUse(error),
        };
        self.undone(trial.revert().await.map(|()| true), reason)
            .await
    }

    async fn keep(&self, trial: Trial, mut doubts: Vec<String>) -> Status {
        let outcome = &self.outcome;
        match trial.keep().await {
            Ok(()) => {
                self.remember(Some(self.wanted.profile.clone())).await;
                // The user has taken time to answer. A connection that has dropped since is no
                // reason to undo what they want to keep, but the status must not say that it is
                // in use.
                let check = async {
                    self.look_again(&mut doubts).await;
                    require_in_use(&self.bus, &self.link()?, &self.wanted.profile).await
                };
                match check.await {
                    Ok(()) => self.in_use(&doubts, "kept"),
                    Err(error) => {
                        let error = self.why_not_in_use(error).await;
                        Err(format!("Profile kept, but not in use: {error}. {outcome}"))
                    }
                }
            }
            Err(error) if error.is_unconfirmed() => {
                let target = self.wanted.target.clone();
                self.send(BackendEvent::ProfileUnconfirmed { target }).await;
                Err(format!(
                    "Not confirmed that the profile was kept: {error}. {outcome}"
                ))
            }
            // The helper undoes it, but nobody says whether that has worked.
            Err(error) => {
                self.forget_kept().await;
                let outcome = self.outcome_without_profile(false).await;
                Err(format!("Profile not kept: {error}. {outcome}"))
            }
        }
    }

    // -----------------------------------------------------------------------
    // Through resolved
    // -----------------------------------------------------------------------

    /// Sets the mode of the profile on the adapter of `network`, which networkd does not manage,
    /// and has the user keep it if it has changed. resolved takes the mode, but does not undo it
    /// by itself, so that is up to netui, see [`ModeTrial`].
    ///
    /// An error of the outer `Result` is why the mode was not sent to resolved. The link then
    /// has the one it had, and nothing is on trial.
    pub async fn use_resolved(
        &self,
        network: &WifiNetwork,
        changed: &ChangedAdapters,
        unkept: &UnkeptModes,
        cancel: &mut Cancel,
    ) -> Result<Status, BackendError> {
        let wanted = &self.wanted;
        let mode = wanted.profile.dns_over_tls;
        self.progress(dns_pending_message(&self.outcome)).await;

        // Until the mode is sent, there is nothing to wait for if the user cancels.
        let trial = if wanted.is_changed {
            let kept = wanted.kept.as_ref();
            let kept = kept.map_or(DnsOverTlsMode::Default, |kept| kept.dns_over_tls);
            let begin = ModeTrial::begin(&self.bus, unkept, changed, network, kept, mode);
            Some(cancel.before(begin).await?)
        } else {
            None
        };
        let prepare = async {
            let change = ModeChange::prepare(&self.bus, changed, network, mode).await?;
            self.require_connection().await?;
            Ok(change)
        };
        let change = match cancel.before(prepare).await {
            Ok(change) if !cancel.is_requested() => change,
            result => {
                if let Some(trial) = trial {
                    trial.discard();
                }
                return Err(result.err().unwrap_or(BackendError::Canceled));
            }
        };
        Ok(match trial {
            Some(trial) => self.try_mode(trial, change, cancel).await,
            None => self.set_kept_mode(change, cancel).await,
        })
    }

    /// Sets a mode that was kept before, so there is nothing to undo.
    async fn set_kept_mode(&self, change: ModeChange, cancel: &mut Cancel) -> Status {
        let mode = self.wanted.profile.dns_over_tls;
        let not_set = async |error| {
            let outcome = self.outcome_without_profile(false).await;
            Err(format!("{}. {outcome}", mode_not_set(mode, &error)))
        };

        let set = tokio::select! {
            biased;
            // It is sent as soon as this is polled.
            set = change.send(true) => set,
            () = cancel.requested() => {
                let outcome = self.outcome_without_profile(false).await;
                return Err(format!(
                    "DoT not confirmed: canceled while it was being set. {outcome}"
                ));
            }
        };
        let mut doubts = match accepted(set) {
            Ok(doubts) => doubts,
            Err(error) => return not_set(error).await,
        };
        doubts.extend(self.doubt_about_mode().await);
        forget_leftover(&self.bus, self.wanted.target.interface());
        // The checks can have taken a while.
        if let Err(error) = require_mode(&self.bus, self.wanted.target.interface(), mode).await {
            return not_set(error).await;
        }
        if let Err(error) = self.require_connection().await {
            let subject = subject(&self.wanted.target);
            return Err(format!("Profile not in use: {error}. {subject}"));
        }
        self.in_use(&doubts, "in use")
    }

    /// Sets a mode that is on trial, and has the user keep it.
    async fn try_mode(&self, trial: ModeTrial, change: ModeChange, cancel: &mut Cancel) -> Status {
        // It is sent as soon as this is polled.
        let mut setting = pin!(change.send(false));
        let mut is_canceled = false;
        let set = tokio::select! {
            biased;
            set = &mut setting => set,
            () = cancel.requested() => {
                // The call cannot be taken back, and a password would still make it count. So
                // it has to end before the mode can be undone.
                is_canceled = true;
                let outcome = &self.outcome;
                self.progress(format!("Canceling. Close any question for a password. {outcome}"))
                    .await;
                setting.await
            }
        };
        // Without an answer, polkit may still be asking.
        let is_unanswered = |error: &BackendError| {
            error.is_timeout() || matches!(error, BackendError::UnknownDnsOverTls(_))
        };
        if !set.as_ref().is_err_and(is_unanswered) {
            trial.answered();
        }
        let mut doubts = match accepted(set) {
            Ok(doubts) => doubts,
            Err(error) => return self.mode_failed(trial, &error).await,
        };
        if is_canceled {
            return self.undone(trial.undo().await, Undone::ByUser).await;
        }
        // The adapter can have joined another network while someone typed a password.
        if let Err(error) = self.require_connection().await {
            let reason = Undone::NotInUse(error);
            return self.undone(trial.undo().await, reason).await;
        }
        doubts.extend(self.doubt_about_mode().await);

        // The risk is over once the question is answered.
        let asked = [&doubts[..], trial.risk.as_slice()].concat();
        let reason = match self.ask(&asked, cancel).await {
            Answer::Keep => return self.keep_mode(trial, doubts).await,
            Answer::Undo => Undone::ByUser,
            Answer::TimeOver => Undone::NobodyAnswered,
        };
        self.undone(trial.undo().await, reason).await
    }

    /// resolved did not accept the mode on trial, or does not use it.
    async fn mode_failed(&self, trial: ModeTrial, error: &BackendError) -> Status {
        let failure = mode_not_set(self.wanted.profile.dns_over_tls, error);
        let may_be_set =
            error.is_unconfirmed() || matches!(error, BackendError::OtherDnsOverTlsMode { .. });
        if matches!(error, BackendError::UnknownDnsOverTls(_)) {
            self.forget_kept().await;
        }
        let is_as_before = if may_be_set {
            match trial.undo().await {
                Ok(is_as_before) => is_as_before,
                Err(error) => {
                    self.forget_kept().await;
                    let outcome = self.outcome_without_profile(false).await;
                    return Err(format!("{failure}. {}. {outcome}", undo_failed(&error)));
                }
            }
        } else {
            // The connection can have dropped since, and the mode with it.
            let is_as_before = trial.has_mode_before().await;
            trial.discard();
            is_as_before
        };
        let outcome = self.outcome_without_profile(is_as_before).await;
        Err(format!("{failure}. {outcome}"))
    }

    async fn keep_mode(&self, trial: ModeTrial, mut doubts: Vec<String>) -> Status {
        self.look_again(&mut doubts).await;
        // Last, because the mode can be gone since the question was asked, or the network.
        let check = async {
            trial.require_in_use().await?;
            self.require_connection().await
        };
        if let Err(error) = check.await {
            let reason = Undone::NotInUse(error);
            return self.undone(trial.undo().await, reason).await;
        }
        let Some(written) = trial.keep() else {
            return Err(format!(
                "Profile not kept: netui is ending. {}",
                self.outcome
            ));
        };
        if let Err(error) = written {
            self.send(BackendEvent::Log(format!(
                "[DNS] After a restart, netui will not reset the DoT mode of {} for other \
                 networks: {error}",
                self.wanted.target.interface()
            )))
            .await;
        }
        self.remember(Some(self.wanted.profile.clone())).await;
        self.in_use(&doubts, "kept")
    }

    /// Why the mode may have no effect. For Strict, [`ModeChange::send`] has looked at that.
    async fn doubt_about_mode(&self) -> Option<String> {
        let profile = &self.wanted.profile;
        if profile.dns_over_tls != DnsOverTlsMode::Off {
            return None;
        }
        let (bus, interface) = (&self.bus, self.wanted.target.interface());
        doubt_about_lookups(bus, interface, profile, bus.timeouts.call).await
    }

    // -----------------------------------------------------------------------
    // Both
    // -----------------------------------------------------------------------

    /// Asks the user to keep the profile.
    async fn ask(&self, doubts: &[String], cancel: &mut Cancel) -> Answer {
        let limit: Duration = self.bus.timeouts.keep;
        let (answer, mut answers) = mpsc::channel(1);
        let question = KeepQuestion {
            ssid: match &self.wanted.target {
                ConfigTarget::Ethernet { .. } => None,
                target @ ConfigTarget::Wifi { .. } => Some(target.display_name().into_owned()),
            },
            interface: self.wanted.target.interface().into(),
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

    /// After the user has answered: if nothing spoke against the profile before, something may
    /// now.
    async fn look_again(&self, doubts: &mut Vec<String>) {
        if doubts.is_empty() {
            let interface = self.wanted.target.interface();
            doubts.extend(doubt_now(&self.bus, interface, &self.wanted.profile).await);
        }
    }

    /// To be called if it is not certain that a profile was undone. The next one is then applied in
    /// any case, also if it is the one that was kept before. The check alone would not notice what
    /// is left, because it looks only at what that one sets.
    pub async fn forget_kept(&self) {
        self.remember(None).await;
    }

    async fn remember(&self, profile: Option<Profile>) {
        let target = self.wanted.target.clone();
        self.send(BackendEvent::ProfileKept { target, profile })
            .await;
    }

    /// The status for a profile that was confirmed just now.
    fn in_use(&self, doubts: &[String], state: &str) -> Status {
        let outcome = &self.outcome;
        if doubts.is_empty() {
            let settings = describe(&self.wanted.profile);
            let interface = self.wanted.target.interface();
            Ok(format!("{outcome}, {settings} {state} on {interface}"))
        } else {
            Err(format!("{}. {outcome}, profile {state}", doubts.join(". ")))
        }
    }

    /// The status after undoing the profile. `result` is how that went, and whether the settings
    /// from before are in use again.
    async fn undone(&self, result: Result<bool, BackendError>, reason: Undone) -> Status {
        let outcome = match reason {
            // It may be back by now, but that is not the same connection.
            Undone::NotInUse(BackendError::ConnectionLost { .. }) => subject(&self.wanted.target),
            _ => {
                let is_as_before = matches!(result, Ok(true));
                self.outcome_without_profile(is_as_before).await
            }
        };
        if let Err(error) = result {
            self.forget_kept().await;
            return Err(format!("{}. {outcome}", undo_failed(&error)));
        }
        match reason {
            Undone::ByUser => Ok(format!("Profile undone. {outcome}")),
            Undone::NobodyAnswered => Err(format!(
                "Profile undone, nobody kept it within {} s. {outcome}",
                self.bus.timeouts.keep.as_secs()
            )),
            Undone::NotInUse(error) => {
                let error = self.why_not_in_use(error).await;
                Err(format!("Profile undone: {error}. {outcome}"))
            }
        }
    }
}
