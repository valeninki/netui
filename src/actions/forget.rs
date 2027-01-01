//! Forgets a Wi-Fi network, together with its profile.

use netui_helper::Link;
use tokio::{sync::mpsc, task::AbortHandle};

use super::{
    Actions, Done,
    apply::{Removal, Status, finished, links_with_profile, remove_profile},
    connect::reset_mode,
};
use crate::{
    backend::{
        BackendError,
        bus::{Bus, Cancel},
        forget_network, has_saved_namesake, iwd_adapter,
        kept::KeptMode,
        networkd::LinkReader,
        resolved::{ChangedAdapters, DnsLink},
        unkept::is_on_trial,
    },
    event::BackendEvent,
    model::{WifiNetwork, WifiService},
};

/// Forgets `network`, and then takes out of use what netui has kept for it.
pub fn start_forgetting(actions: &mut Actions, network: WifiNetwork) {
    let adapter = &network.objects.adapter;
    let forgetting = Forgetting {
        bus: actions.bus.clone(),
        events: actions.events.clone(),
        changed: actions.changed.clone(),
        earlier: actions.adapter_task(adapter),
        earlier_elsewhere: actions.other_adapter_tasks(adapter),
        network,
    };
    actions.start(None, move |mut cancel| async move {
        Done::from(forgetting.run(&mut cancel).await)
    });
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
