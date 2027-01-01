//! What the backends and the running action tell the app.

use netui_helper::Profile;
use std::time::Instant;
use tokio::sync::mpsc;

use crate::{
    model::{ConfigTarget, NetworkInterface, WifiConfig, WifiNetwork},
    secret::Secret,
};

/// What works or fails on its own. The error of one stays until that one works again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Wifi,
    /// Scan requests, which fail and recover apart from reading the list.
    WifiScan,
    Networkd,
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    WifiScanStateChanged(bool),
    WifiTurnedOff,
    /// netui no longer uses the service that has listed the networks: `stopped` if it is not
    /// running any more, or else another one that has started, or a bus that was lost.
    WifiServiceLeft {
        stopped: Option<&'static str>,
    },
    WifiNetworksUpdated {
        networks: Vec<WifiNetwork>,
        /// How many actions had ended when the backend began to read the list. If another
        /// has ended since, the list may show what was true before it, and is ignored. The
        /// backend then reads it again.
        actions_seen: u64,
    },
    InterfacesUpdated(Vec<NetworkInterface>),
    /// Every action sends exactly one, and nothing else that changes the status, also when
    /// it is canceled. The exceptions are [`BackendEvent::ActionProgress`] before it and
    /// [`BackendEvent::DnsOverTlsSet`] after it.
    ActionCompleted(Result<String, String>),
    /// What the running action does now. Its question is over.
    ActionProgress(String),
    /// iwd needs the passphrase of the network that the running action joins, and waits for it.
    /// Dropping `answer` refuses. The action ends the question if that takes too long.
    AskPassword {
        network: WifiNetwork,
        answer: mpsc::Sender<Secret>,
    },
    /// The running action has put a profile into use. It undoes that unless it is told to keep
    /// it, also if the answer comes too late.
    KeepProfile {
        question: KeepQuestion,
        answer: mpsc::Sender<bool>,
    },
    /// The profile that is in use for a network without being on trial. `None` if netui cannot
    /// tell which one that is.
    ProfileKept {
        target: ConfigTarget,
        profile: Option<Profile>,
    },
    /// What was found in networkd's directory when netui started, once. Only kept profiles are
    /// in `found`. `notes` say what was left out. What the user has done since then is not
    /// overwritten. Not taken while an action runs: a change on trial would be read as it is, so
    /// they are read again once it has ended.
    ProfilesRead {
        found: Vec<StoredProfile>,
        notes: Vec<String>,
    },
    /// The profile of the default settings that was kept is removed again, so there is none.
    ProfileRemoved {
        target: ConfigTarget,
    },
    /// The user has forgotten a network, and no other one with that name is saved. So what was
    /// saved here for `ssid` is not for any network now.
    NetworkForgotten {
        ssid: Vec<u8>,
        /// `None` for every adapter.
        interface: Option<String>,
        /// Where netui cannot tell that nothing of it is in use any more.
        uncertain: Vec<String>,
    },
    /// The user wants to keep the profile, but nobody has confirmed that it was kept. So a network
    /// uses it from now on, as if it had been saved before connecting.
    ProfileUnconfirmed {
        target: ConfigTarget,
    },
    /// How resetting the DNS-over-TLS mode after an action has ended.
    DnsOverTlsSet {
        /// The number of the action, see [`crate::app::App::action_number`]. A success only
        /// replaces the status that this action completed with. A failure is always shown.
        action: u64,
        result: Result<String, String>,
    },
    Log(String),
    /// Repeated for as long as it keeps failing.
    Failed {
        source: Source,
        error: String,
    },
    /// The source works again. A list that arrives says the same for its source.
    Recovered(Source),
}

/// The question whether to keep a profile. Holds raw text. Sanitize it before drawing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepQuestion {
    /// `None` on Ethernet.
    pub ssid: Option<String>,
    pub interface: String,
    /// What the profile sets.
    pub settings: String,
    /// Reasons why the profile may not do what it is for.
    pub doubts: Vec<String>,
    /// When the profile is undone if nobody answers.
    pub until: Instant,
}

impl KeepQuestion {
    /// Rounded up, so that it says 0 only when the time is over.
    pub fn seconds_left(&self, now: Instant) -> u64 {
        let left = self.until.saturating_duration_since(now);
        left.as_millis().div_ceil(1000) as u64
    }
}

/// A profile that was kept before netui was started.
#[derive(Debug, Clone)]
pub struct StoredProfile {
    pub target: ConfigTarget,
    pub profile: Profile,
    /// What the editor shows for it.
    pub config: WifiConfig,
}
