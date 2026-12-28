//! Puts the profile of a link into use, checks it, and has the user keep it.
//!
//! A profile that has changed is on trial until the user keeps it. Whatever else happens, it is
//! undone. Nothing here says that a setting is in use before networkd and resolved have confirmed
//! it.
//!
//! Nothing here joins or leaves a network either. If a profile could not be tried, it is up to
//! the caller what happens to the connection.

use std::{
    pin::pin,
    time::{Duration, Instant},
};

use netui_helper::{DnsOverTlsMode, Link, Profile};
use tokio::{sync::mpsc, time::sleep};

use crate::{
    app::{BackendEvent, KeepQuestion, WantedProfile},
    backend::{
        BackendError, WifiNetwork,
        bus::{Bus, Cancel},
        helper::{NotApplied, Trial},
        profile::{confirm, doubt_about_lookups, doubt_now, require_in_use},
        resolved::{ChangedAdapters, ModeChange, ServerMemory, require_mode},
        unkept::{ModeTrial, UnkeptModes, forget_leftover},
    },
};

/// How an action ended, see [`BackendEvent::ActionCompleted`].
pub type Status = Result<String, String>;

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
    }
}

pub fn undo_failed(error: &BackendError) -> String {
    match error {
        // It says itself what is left of the profile.
        BackendError::Helper(message) => format!("Problem with undoing the profile: {message}"),
        error => format!("Not confirmed that the profile was undone: {error}"),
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
    /// What the action has achieved whatever becomes of the profile. It ends every status.
    pub outcome: String,
}

impl Applier {
    /// Fails if networkd could not match the names literally. There cannot be a profile then.
    pub fn link(&self) -> Result<Link, BackendError> {
        Ok(self.wanted.target.link()?)
    }

    async fn send(&self, event: BackendEvent) {
        let _ = self.events.send(event).await;
    }

    pub async fn progress(&self, text: impl Into<String>) {
        self.send(BackendEvent::ActionProgress(text.into())).await;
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
        Trial::start(&self.bus, &link, profile, &self.events, cancel).await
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
            return match checked {
                Ok(doubts) => self.in_use(&doubts, "in use"),
                Err(BackendError::Canceled) => {
                    Err(format!("Stopped checking the profile. {outcome}"))
                }
                Err(error) => {
                    // So that it is applied again next time.
                    self.remember(None).await;
                    Err(format!("Profile not in use: {error}. {outcome}"))
                }
            };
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
        self.undone(trial.revert().await, reason)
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
                    Err(error) => Err(format!("Profile kept, but not in use: {error}. {outcome}")),
                }
            }
            Err(error) if error.is_unconfirmed() => {
                self.remember(None).await;
                Err(format!(
                    "Not confirmed that the profile was kept: {error}. {outcome}"
                ))
            }
            // The helper undoes it.
            Err(error) => Err(format!("Profile not kept: {error}. {outcome}")),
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
        let prepare = ModeChange::prepare(&self.bus, changed, network, mode);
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
        let outcome = &self.outcome;
        let mode = self.wanted.profile.dns_over_tls;
        let not_set = |error| Err(format!("{}. {outcome}", mode_not_set(mode, &error)));

        let set = tokio::select! {
            biased;
            // It is sent as soon as this is polled.
            set = change.send(true) => set,
            () = cancel.requested() => {
                return Err(format!(
                    "DoT not confirmed: canceled while it was being set. {outcome}"
                ));
            }
        };
        let mut doubts = match accepted(set) {
            Ok(doubts) => doubts,
            Err(error) => return not_set(error),
        };
        doubts.extend(self.doubt_about_mode().await);
        forget_leftover(&self.bus, self.wanted.target.interface());
        // The checks can have taken a while.
        match require_mode(&self.bus, self.wanted.target.interface(), mode).await {
            Ok(()) => self.in_use(&doubts, "in use"),
            Err(error) => not_set(error),
        }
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
        if !set.as_ref().is_err_and(BackendError::is_timeout) {
            trial.answered();
        }
        let mut doubts = match accepted(set) {
            Ok(doubts) => doubts,
            Err(error) => return self.mode_failed(trial, &error).await,
        };
        if is_canceled {
            return self.undone(trial.undo().await, Undone::ByUser);
        }
        doubts.extend(self.doubt_about_mode().await);

        // The risk is over once the question is answered.
        let asked = [&doubts[..], trial.risk.as_slice()].concat();
        let reason = match self.ask(&asked, cancel).await {
            Answer::Keep => return self.keep_mode(trial, doubts).await,
            Answer::Undo => Undone::ByUser,
            Answer::TimeOver => Undone::NobodyAnswered,
        };
        self.undone(trial.undo().await, reason)
    }

    /// resolved did not accept the mode on trial, or does not use it.
    async fn mode_failed(&self, trial: ModeTrial, error: &BackendError) -> Status {
        let outcome = &self.outcome;
        let failure = mode_not_set(self.wanted.profile.dns_over_tls, error);
        let may_be_set =
            error.is_unconfirmed() || matches!(error, BackendError::OtherDnsOverTlsMode { .. });
        if !may_be_set {
            trial.discard();
        } else if let Err(error) = trial.undo().await {
            return Err(format!("{failure}. {}. {outcome}", undo_failed(&error)));
        }
        Err(format!("{failure}. {outcome}"))
    }

    async fn keep_mode(&self, trial: ModeTrial, mut doubts: Vec<String>) -> Status {
        self.look_again(&mut doubts).await;
        // Last, because the mode can be gone since the question was asked.
        if let Err(error) = trial.require_in_use().await {
            return self.undone(trial.undo().await, Undone::NotInUse(error));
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
            ssid: self.wanted.target.display_name().into_owned(),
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

    /// The status after going back to the settings before. `result` is how that went.
    fn undone(&self, result: Result<(), BackendError>, reason: Undone) -> Status {
        let outcome = &self.outcome;
        if let Err(error) = result {
            return Err(format!("{}. {outcome}", undo_failed(&error)));
        }
        match reason {
            Undone::ByUser => Ok(format!("Profile undone. {outcome}")),
            Undone::NobodyAnswered => Err(format!(
                "Profile undone, nobody kept it within {} s. {outcome}",
                self.bus.timeouts.keep.as_secs()
            )),
            Undone::NotInUse(error) => Err(format!("Profile undone: {error}. {outcome}")),
        }
    }
}
