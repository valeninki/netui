//! The profiles that were kept before netui was started, read from networkd's directory.
//!
//! The helper writes them for everyone to read. Nothing here asks the helper or a password, and
//! it is done once.

use std::{fs, io, path::Path};

use netui_helper::{Link, Profile, store};
use tokio::sync::mpsc;

use super::{bus::Bus, kept::KeptMode, resolved::LinkMode};
use crate::{
    event::{BackendEvent, StoredProfile},
    model::{ConfigTarget, WifiConfig},
};

/// Reads the profiles in the background, so that the first screen does not wait for the disk.
pub fn spawn(bus: Bus, events: mpsc::Sender<BackendEvent>) {
    tokio::spawn(async move {
        let read = tokio::task::spawn_blocking(move || read(&bus));
        if let Ok(event) = read.await {
            let _ = events.send(event).await;
        }
    });
}

/// Every profile in the directory that was kept and that the editor can show. The others are
/// skipped, and the ones that have the name of a profile are named in a note.
pub fn read(bus: &Bus) -> BackendEvent {
    let directory = bus.network_files().netui;
    let (mut found, mut notes) = (Vec::new(), Vec::new());
    for name in names(&directory, &mut notes) {
        let Some(link) = store::link_of_file(&name) else {
            continue;
        };
        let profile = match store::read_kept(&directory, &name) {
            // What a failed removal leaves. It is not taken, so that joining is what it was.
            Ok((_, profile)) if profile == Profile::default() => continue,
            Ok((_, profile)) if has_newer_mode(bus, &link, &profile) => {
                Err("a mode that netui kept through resolved may outrank it".to_owned())
            }
            Ok((link, profile)) => WifiConfig::showing(&profile)
                .map(|config| (link, profile, config))
                .ok_or("the editor cannot show it as it is".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        match profile {
            Ok((link, profile, config)) => found.push(StoredProfile {
                target: ConfigTarget::of_link(&link),
                profile,
                config,
            }),
            Err(reason) => notes.push(format!("Profile of {} not counted: {reason}", about(&link))),
        }
    }
    BackendEvent::ProfilesRead { found, notes }
}

/// The names in the directory, in order. None if there is no directory, which is how it is until
/// the first profile.
fn names(directory: &Path, notes: &mut Vec<String>) -> Vec<String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            notes.push(format!("Cannot look for kept profiles: {error}"));
            return Vec::new();
        }
    };
    let mut names: Vec<_> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn about(link: &Link) -> String {
    match link {
        Link::Ethernet { interface } => interface.as_str().into(),
        Link::Wifi { interface, ssid } => format!("{} on {}", ssid.as_str(), interface.as_str()),
    }
}

/// Whether netui has kept a DNS-over-TLS mode for the network of `link` on the same adapter, other
/// than the one that `profile` has and sets alone. A file for networkd outranks a mode, so one that
/// was kept later would not be in use. A profile with only a mode on a link that networkd does not
/// manage is what resolved was told, and netui has written that down.
fn has_newer_mode(bus: &Bus, link: &Link, profile: &Profile) -> bool {
    let Link::Wifi { interface, ssid } = link else {
        return false;
    };
    let Some(kept) = KeptMode::written(bus, interface.as_str()) else {
        return false;
    };
    // The mode of an interface that is gone is gone as well.
    let is_there = bus.links().join(interface.as_str()).exists();
    if kept.ssid != ssid.as_str().as_bytes() || !is_there {
        return false;
    }
    let sets_only_mode = profile.address.is_none() && profile.dns_servers.as_slice().is_empty();
    !(sets_only_mode && LinkMode::from(profile.dns_over_tls) == kept.mode)
}
