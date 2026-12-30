//! A DNS-over-TLS mode that is set through resolved, and that nobody has kept yet.
//!
//! On a link that networkd manages, the helper undoes what is not kept, however netui ends.
//! resolved does nothing like that, so on the other links it is up to netui:
//!
//! - If the user quits, the action that has set the mode undoes it first. See
//!   [`UnkeptModes::close`].
//! - If a signal or a panic ends netui, [`UnkeptModes::undo_at_once`] does it, without the rest
//!   of netui.
//! - If netui is killed, or one of these fails, a [`Marker`] is left, and the next netui undoes
//!   the mode. See [`leftovers`].
//!
//! Once a mode is kept, it is up to [`KeptMode`].

use std::{
    fs::{DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use zbus::OwnedObjectPath;

use super::{
    BackendError, DnsOverTlsMode,
    bus::Bus,
    is_on_another_network,
    kept::{KeptMode, parse_ssid},
    resolved::{Changed, ChangedAdapters, DnsLink, LinkMode, RESOLVED},
};
use crate::model::WifiNetwork;

/// The marker of a link has this and the name of the interface as its name.
const PREFIX: &str = "unkept-dot-";

/// What netui did to a link.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    interface: String,
    /// resolved forgets the mode of a link that is removed. If the interface comes back, its
    /// index is another one.
    ifindex: i32,
    set: LinkMode,
    /// What to go back to, unless the link is connected to another network: the mode that was
    /// kept for this one, or else `original`. See [`Self::mode_to_restore`].
    before: LinkMode,
    /// The mode from before netui changed it for any network.
    original: LinkMode,
    /// The name of the network that the mode is for, as it was broadcast.
    ssid: Vec<u8>,
}

impl Change {
    /// For [`ChangedAdapters`], once the link has `mode`.
    fn changed_to(&self, mode: LinkMode) -> Changed {
        Changed {
            interface: self.interface.clone(),
            ifindex: self.ifindex,
            original: self.original,
            ssid: self.ssid.clone(),
            mode,
        }
    }

    fn parse(interface: &str, text: &str) -> Option<Self> {
        let text: Value = serde_json::from_str(text.lines().next()?).ok()?;
        let mode = |key: &str| LinkMode::parse(text.get(key)?.as_str()?);
        Some(Self {
            interface: interface.into(),
            ifindex: text.get("ifindex")?.as_i64()?.try_into().ok()?,
            set: mode("set")?,
            before: mode("before")?,
            original: mode("original")?,
            ssid: parse_ssid(&text)?,
        })
    }

    fn to_line(&self) -> String {
        let change = json!({
            "ifindex": self.ifindex,
            "set": self.set.as_str(),
            "before": self.before.as_str(),
            "original": self.original.as_str(),
            "ssid": self.ssid,
        });
        format!("{change}\n")
    }

    /// The mode that was there before, unless iwd says in time that the link is connected to
    /// another network than that of the change. Without a connection, iwd most likely joins the
    /// same one again by itself.
    async fn mode_to_restore(&self, bus: &Bus) -> LinkMode {
        if self.before != self.original
            && is_on_another_network(bus, &self.interface, &self.ssid).await
        {
            self.original
        } else {
            self.before
        }
    }

    /// Undoes it if the link still has the mode. Returns whether it had.
    async fn undo(&self, bus: &Bus) -> Result<bool, BackendError> {
        if bus.ifindex(&self.interface).await.ok() != Some(self.ifindex) {
            return Ok(false);
        }
        let link = DnsLink::open(bus, &self.interface).await?;
        if !link.is_set_to(self.set).await? {
            return Ok(false);
        }
        let before = self.mode_to_restore(bus).await;
        link.restore(before).await?;
        // The marker is there to tell the next netui if this fails.
        let _ = self.leave(bus, before);
        Ok(true)
    }

    /// Writes down that the link has `mode` from now on, for the netui that comes next.
    fn leave(&self, bus: &Bus, mode: LinkMode) -> io::Result<()> {
        if mode == self.original {
            KeptMode::forget(bus, &self.interface);
            return Ok(());
        }
        let kept = KeptMode {
            ifindex: self.ifindex,
            ssid: self.ssid.clone(),
            mode,
            original: self.original,
        };
        kept.write(bus, &self.interface)
    }
}

/// A file that says how to undo the [`Change`] of a link. Empty if there is none.
///
/// It is locked while the change belongs to a running netui, and the kernel unlocks it however
/// that one ends. The file is never deleted: another netui may have opened it already, and would
/// then lock a file that nobody else can find.
#[derive(Debug)]
struct Marker {
    file: File,
    interface: String,
}

impl Marker {
    /// `None` if another netui has a mode on trial there.
    fn lock(directory: &Path, interface: &str) -> io::Result<Option<Self>> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join(format!("{PREFIX}{interface}")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                file,
                interface: interface.into(),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    fn read(&self) -> Option<Change> {
        let mut text = String::new();
        (&self.file).read_to_string(&mut text).ok()?;
        Change::parse(&self.interface, &text)
    }

    /// In one call and before the rest is cut off, so that there is a complete first line at any
    /// time.
    fn write(&self, change: &Change) -> io::Result<()> {
        let line = change.to_line();
        self.file.write_all_at(line.as_bytes(), 0)?;
        self.file.set_len(line.len() as u64)
    }

    fn clear(&self) {
        // This cannot fail for a file that is open for writing.
        let _ = self.file.set_len(0);
    }
}

impl Drop for Marker {
    /// Closing the file is not enough: a process that is being started has a copy of it for a
    /// moment, and the lock would last as long as that. The tests start many.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[derive(Debug)]
struct OnTrial {
    change: Change,
    marker: Option<Arc<Marker>>,
    /// Whether resolved has answered. Until then, someone can still allow the mode.
    is_answered: bool,
    /// Whether netui ends right now, and undoes this without asking anyone.
    is_ending: bool,
}

impl OnTrial {
    /// What to do about it if netui ends without undoing it.
    fn advice(&self) -> String {
        let interface = &self.change.interface;
        if self.marker.is_some() {
            "The next start of netui tries again".into()
        } else {
            format!("To undo it, run: resolvectl revert {interface}")
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// netui is about to end, so nothing may be put on trial any more.
    is_closed: bool,
    /// At most one, because only one action runs at a time.
    on_trial: Option<OnTrial>,
}

/// The mode that is on trial, if there is one.
#[derive(Debug, Clone, Default)]
pub struct UnkeptModes(Arc<Mutex<State>>);

impl UnkeptModes {
    /// Returns whether a mode is on trial, which has to be kept or undone before netui ends.
    /// From now on, there will be no other one.
    pub fn close(&self) -> bool {
        let mut state = self.state();
        state.is_closed = true;
        state.on_trial.is_some()
    }

    /// Whether netui is about to end, see [`Self::close`].
    pub fn is_closed(&self) -> bool {
        self.state().is_closed
    }

    /// If a mode is still on trial: what the user has to know if netui ends now.
    pub fn left_behind(&self) -> Option<String> {
        let state = self.state();
        let on_trial = state.on_trial.as_ref()?;
        Some(format!(
            "The DoT mode of {} was not undone. {}",
            on_trial.change.interface,
            on_trial.advice()
        ))
    }

    /// Undoes the mode on trial for a netui that cannot go on. Blocks, but not for long. Returns
    /// what the user has to know, if this fails.
    ///
    /// Everything happens in a thread of its own. This one may be running tasks, or have
    /// panicked with the state locked.
    pub fn undo_at_once(&self, bus: &Bus) -> Option<String> {
        let limit = bus.timeouts.exit;
        let (done, result) = mpsc::channel();
        let (modes, bus) = (self.clone(), bus.clone());
        let started = thread::Builder::new()
            .name("undo".into())
            .spawn(move || done.send(modes.undo_within(&bus, limit)));
        match started {
            Ok(_) => result
                .recv_timeout(limit + Duration::from_secs(1))
                .unwrap_or_else(|_| Some("Not confirmed that the DoT mode was undone".into())),
            Err(error) => Some(format!("Cannot undo the DoT mode: {error}")),
        }
    }

    fn undo_within(&self, bus: &Bus, limit: Duration) -> Option<String> {
        let (change, is_answered) = {
            let mut state = self.state();
            state.is_closed = true;
            let on_trial = state.on_trial.as_mut()?;
            on_trial.is_ending = true;
            (on_trial.change.clone(), on_trial.is_answered)
        };
        let undone = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| BackendError::Operation(error.to_string()))
            .and_then(|runtime| {
                runtime.block_on(async {
                    tokio::time::timeout(limit, change.undo(bus))
                        .await
                        .unwrap_or_else(|_| Err(BackendError::no_answer(RESOLVED)))
                })
            });

        let state = self.state();
        // Otherwise the action has undone it meanwhile.
        let on_trial = state.on_trial.as_ref()?;
        let problem = match undone {
            Ok(was_set) if was_set || is_answered => {
                if let Some(marker) = &on_trial.marker {
                    marker.clear();
                }
                return None;
            }
            Ok(_) => "a question for a password may still be open".into(),
            Err(error) => error.to_string(),
        };
        let interface = &change.interface;
        Some(format!(
            "Not confirmed that the DoT mode of {interface} was undone: {problem}. {}",
            on_trial.advice()
        ))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A mode that netui is about to set, or has set, until it is kept or undone. If this is dropped
/// before that, the marker stays, and the next netui undoes the mode.
pub struct ModeTrial {
    bus: Bus,
    modes: UnkeptModes,
    link: DnsLink,
    changed: ChangedAdapters,
    adapter: OwnedObjectPath,
    /// What netui has done to the adapter before.
    changed_before: Option<Changed>,
    change: Change,
    marker: Option<Arc<Marker>>,
    /// An earlier change that could not be undone, if the link still has its mode.
    left: Option<Change>,
    /// Why nobody would undo the mode if netui were killed.
    pub risk: Option<String>,
}

impl ModeTrial {
    /// To be called before `mode` is set for `network`. `kept` is the mode that the user has
    /// kept for it, if any.
    pub async fn begin(
        bus: &Bus,
        modes: &UnkeptModes,
        changed: &ChangedAdapters,
        network: &WifiNetwork,
        kept: DnsOverTlsMode,
        mode: DnsOverTlsMode,
    ) -> Result<Self, BackendError> {
        let (adapter, interface) = (&network.objects.adapter, &network.objects.interface);
        let link = DnsLink::open(bus, interface).await?;

        let locked = bus
            .markers()
            .and_then(|directory| Marker::lock(&directory, interface));
        let (marker, mut problem) = match locked {
            Ok(Some(marker)) => (Some(Arc::new(marker)), None),
            Ok(None) => {
                return Err(BackendError::Unavailable(format!(
                    "another netui has a mode on trial on {interface}"
                )));
            }
            Err(error) => (None, Some(error)),
        };
        let left = match marker.as_ref().and_then(|marker| marker.read()) {
            Some(left) if left.ifindex == link.ifindex() && link.is_set_to(left.set).await? => {
                Some(left)
            }
            _ => None,
        };
        // What another network has got from netui, or what nobody has kept, is not what was
        // there before.
        let changed_before = changed.get(adapter);
        let known = changed_before.as_ref().map(|changed| changed.original);
        let earlier = KeptMode::find(bus, interface).await?;
        let original = match (known, &left, &earlier) {
            (Some(original), ..) => original,
            (None, Some(left), _) => left.original,
            (None, None, Some(earlier)) => earlier.original,
            (None, None, None) => link.own_mode().await?,
        };
        let ssid = &network.ssid_bytes;
        let before = if kept != DnsOverTlsMode::Default {
            kept.into()
        } else if let Some(left) = left.as_ref().filter(|left| left.ssid == *ssid) {
            left.before
        } else if let Some(earlier) = earlier.filter(|earlier| earlier.ssid == *ssid) {
            earlier.mode
        } else {
            original
        };

        let change = Change {
            interface: interface.clone(),
            ifindex: link.ifindex(),
            set: mode.into(),
            before,
            original,
            ssid: ssid.clone(),
        };
        {
            let mut state = modes.state();
            if state.is_closed {
                return Err(BackendError::Canceled);
            }
            if let Some(marker) = &marker {
                problem = marker.write(&change).err();
            }
            state.on_trial = Some(OnTrial {
                change: change.clone(),
                marker: marker.clone(),
                is_answered: false,
                is_ending: false,
            });
        }
        // Until a reset has worked, the mode is still that of the network it was set for.
        if changed_before.is_none() || mode != DnsOverTlsMode::Default {
            changed.set(adapter, Some(change.changed_to(change.set)));
        }
        Ok(Self {
            bus: bus.clone(),
            modes: modes.clone(),
            link,
            changed: changed.clone(),
            adapter: adapter.clone(),
            changed_before,
            change,
            marker,
            left,
            risk: problem
                .map(|error| format!("If netui is killed now, the DoT mode stays: {error}")),
        })
    }

    /// resolved has answered, so the mode cannot be set later.
    pub fn answered(&self) {
        if let Some(on_trial) = &mut self.modes.state().on_trial {
            on_trial.is_answered = true;
        }
    }

    /// Fails unless the link has the mode right now. It can lose it at any time, for example
    /// because iwd reverts the link when the connection drops.
    pub async fn require_in_use(&self) -> Result<(), BackendError> {
        self.link.require_mode(self.change.set).await
    }

    /// Returns `None` if it is too late, because netui is ending and undoes the mode. An error
    /// means that the mode is kept, but that the next netui will not know whose it is.
    ///
    /// This does not look at the link, see [`Self::require_in_use`].
    pub fn keep(self) -> Option<io::Result<()>> {
        let mut state = self.modes.state();
        state.on_trial.take_if(|trial| !trial.is_ending)?;
        // Before the marker is gone, so that there is always one of them.
        let written = self.change.leave(&self.bus, self.change.set);
        self.clear_marker();
        Some(written)
    }

    /// Whether the link certainly has the mode before right now.
    pub async fn has_mode_before(&self) -> bool {
        self.link
            .is_set_to(self.change.before)
            .await
            .unwrap_or(false)
    }

    /// resolved has refused the mode, so there is nothing to undo.
    pub fn discard(self) {
        self.changed.set(&self.adapter, self.changed_before.clone());
        match (&self.marker, &self.left) {
            (Some(marker), Some(left)) => {
                let _ = marker.write(left);
            }
            _ => self.clear_marker(),
        }
    }

    /// Returns whether the link has the mode before. If not, it has the original one, because it
    /// was connected to another network.
    pub async fn undo(self) -> Result<bool, BackendError> {
        let Change { set, original, .. } = self.change;
        let before = self.change.mode_to_restore(&self.bus).await;
        let is_as_before = before == self.change.before;
        let is_answered = |trial: &OnTrial| trial.is_answered;
        let is_answered = self
            .modes
            .state()
            .on_trial
            .as_ref()
            .is_some_and(is_answered);
        let may_be_set = if is_answered {
            self.link.is_set_to(set).await?
        } else {
            // Someone may have typed the password just before the question was taken back.
            self.link.gets_mode(set).await?;
            // If it looks like the mode before, that is because it was never set.
            false
        };
        // Otherwise the mode is gone already, and nobody has to type a password for nothing.
        if may_be_set || !self.link.is_set_to(before).await? {
            self.link.restore(before).await?;
        }
        let _ = self.change.leave(&self.bus, before);
        if !is_answered {
            // netui cannot see that polkit has really dropped the question. So the next
            // connection resets the mode, and so does the next netui.
            return Ok(is_as_before);
        }
        let is_changed = before != original;
        let changed = is_changed.then(|| self.change.changed_to(before));
        self.changed.set(&self.adapter, changed);
        self.clear_marker();
        Ok(is_as_before)
    }

    fn clear_marker(&self) {
        if let Some(marker) = &self.marker {
            marker.clear();
        }
    }
}

impl Drop for ModeTrial {
    fn drop(&mut self) {
        self.modes.state().on_trial = None;
    }
}

/// A mode that was still on trial when another netui ended.
#[derive(Debug)]
pub struct Leftover {
    marker: Marker,
    change: Change,
}

/// What earlier ones have left behind. Changes nothing yet.
pub fn leftovers(bus: &Bus) -> Vec<Leftover> {
    let Ok(directory) = bus.markers() else {
        return Vec::new();
    };
    // Usually, there is no such directory.
    let entries = std::fs::read_dir(&directory).into_iter().flatten();
    entries
        .filter_map(|entry| {
            let name = entry.ok()?.file_name();
            let marker = Marker::lock(&directory, name.to_str()?.strip_prefix(PREFIX)?);
            let marker = marker.ok()??;
            let change = marker.read()?;
            Some(Leftover { marker, change })
        })
        .collect()
}

impl Leftover {
    pub fn interface(&self) -> &str {
        &self.change.interface
    }

    /// Returns whether there was something to undo. If this fails, or is dropped, the next netui
    /// tries again.
    pub async fn undo(&self, bus: &Bus) -> Result<bool, BackendError> {
        let was_set = self.change.undo(bus).await?;
        self.marker.clear();
        Ok(was_set)
    }
}

/// Whether another netui has a mode on trial on `interface` right now.
pub fn is_on_trial(bus: &Bus, interface: &str) -> bool {
    let Ok(directory) = bus.markers() else {
        return false;
    };
    directory.join(format!("{PREFIX}{interface}")).exists()
        && matches!(Marker::lock(&directory, interface), Ok(None))
}

/// Forgets what is left behind for `interface`, because it has got a mode that is not on trial.
pub fn forget_leftover(bus: &Bus, interface: &str) {
    let Ok(directory) = bus.markers() else {
        return;
    };
    if directory.join(format!("{PREFIX}{interface}")).exists()
        && let Ok(Some(marker)) = Marker::lock(&directory, interface)
    {
        marker.clear();
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::{
        backend::kept::tests::link_mode,
        strategies::{config, edited, interface_name, text},
    };

    fn change() -> impl Strategy<Value = Change> {
        let modes = (link_mode(), link_mode(), link_mode());
        let ssid = prop::collection::vec(any::<u8>(), 0..=32);
        (interface_name(), any::<i32>(), modes, ssid).prop_map(
            |(interface, ifindex, (set, before, original), ssid)| Change {
                interface: interface.as_str().into(),
                ifindex,
                set,
                before,
                original,
                ssid,
            },
        )
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn any_change_is_read_back(change in change()) {
            let line = change.to_line();
            prop_assert!(line.ends_with('\n') && line.lines().count() == 1);
            prop_assert_eq!(Change::parse(&change.interface, &line), Some(change));
        }

        #[test]
        fn a_marker_with_anything_in_it_can_be_read(
            text in prop_oneof![
                text(40),
                change().prop_flat_map(|change| edited(change.to_line())),
            ],
        ) {
            let _ = Change::parse("wlan0", &text);
        }
    }

    /// As in a process that is being started, until it runs its own program.
    #[test]
    fn a_copy_of_the_file_does_not_keep_the_lock() {
        let directory = std::env::temp_dir().join(format!("netui-marker-{}", std::process::id()));
        let lock = || Marker::lock(&directory, "wlan0").expect("a marker");
        let marker = lock().expect("a free marker");
        let _copy = marker.file.try_clone().expect("a copy");
        assert!(lock().is_none());

        drop(marker);

        let is_free = lock().is_some();
        std::fs::remove_dir_all(&directory).expect("the directory of the test");
        assert!(is_free);
    }
}
