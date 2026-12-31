//! What the user has saved for each link, and what was kept.

use std::collections::{HashMap, HashSet};

use netui_helper::Profile;

use crate::{
    event::StoredProfile,
    model::{ConfigError, ConfigTarget, WifiConfig, WifiNetwork},
};

/// What a link has to use, on Wi-Fi while it is connected to one network.
#[derive(Debug, Clone)]
pub struct WantedProfile {
    pub target: ConfigTarget,
    pub profile: Profile,
    /// The network that stays connected while its profile is applied at once. `None` on Ethernet,
    /// and for a network that netui joins.
    pub connected: Option<WifiNetwork>,
    /// The one that was kept before, if netui knows it.
    pub kept: Option<Profile>,
    /// Whether it has to be applied and kept first.
    pub is_changed: bool,
    /// Nobody has saved anything for the network, and an undo has failed or may have. So it is not
    /// known what the link uses, and netui leaves it alone.
    pub is_uncertain: bool,
    /// The user has saved the default settings, but netui does not know what was kept before it
    /// was started, if that was a mode or a profile that it could not read. So it has to look
    /// whether `is_changed` is true.
    pub may_replace: bool,
    /// Whether the user has saved it. Otherwise it is netui's own choice for the network.
    pub is_chosen: bool,
    /// If nothing was saved for this adapter: another one with settings for this network.
    pub elsewhere: Option<String>,
}

/// What the user has saved for a link that uses it at once.
pub(super) struct SavedProfile {
    pub(super) target: ConfigTarget,
    pub(super) config: WifiConfig,
    /// See [`WantedProfile::connected`].
    pub(super) connected: Option<WifiNetwork>,
}

/// What the user has done before the profiles on disk were read.
#[derive(Debug, Default)]
struct Touched {
    targets: HashSet<ConfigTarget>,
    /// Networks that were forgotten, on one adapter or on all.
    forgotten: Vec<(Vec<u8>, Option<String>)>,
}

impl Touched {
    fn has(&self, target: &ConfigTarget) -> bool {
        self.targets.contains(target)
            || (self.forgotten.iter())
                .any(|(ssid, interface)| is_forgotten(target, ssid, interface))
    }
}

/// Whether `target` is for a network that was forgotten on `interface`, or on every adapter.
fn is_forgotten(target: &ConfigTarget, ssid: &[u8], interface: &Option<String>) -> bool {
    matches!(target, ConfigTarget::Wifi { ssid: name, .. } if name == ssid)
        && interface
            .as_ref()
            .is_none_or(|only| target.interface() == only)
}

pub(super) struct Profiles {
    /// What the editor shows. For Ethernet and the network that is connected, only what was kept,
    /// or may have been, see [`crate::event::BackendEvent::ProfileUnconfirmed`].
    saved: HashMap<ConfigTarget, WifiConfig>,
    /// It becomes a saved profile if it is kept, and is dropped when the action ends, so that the
    /// editor never shows a profile that was refused or undone.
    just_saved: Option<SavedProfile>,
    /// See [`crate::event::BackendEvent::ProfileKept`]. Without an entry, none was kept in this
    /// session, or it is removed again.
    kept: HashMap<ConfigTarget, Option<Profile>>,
    /// Until the profiles on disk are read.
    touched: Option<Touched>,
}

impl Default for Profiles {
    fn default() -> Self {
        Self {
            saved: HashMap::new(),
            just_saved: None,
            kept: HashMap::new(),
            touched: Some(Touched::default()),
        }
    }
}

impl Profiles {
    /// What the editor shows for `target`.
    pub(super) fn config(&self, target: &ConfigTarget) -> WifiConfig {
        self.saved
            .get(target)
            .cloned()
            .unwrap_or_else(|| match target {
                ConfigTarget::Wifi { .. } => default_wifi_config(&target.display_name()),
                ConfigTarget::Ethernet { .. } => WifiConfig::default(),
            })
    }

    /// What `network` has to use once it is connected.
    pub(super) fn wanted_for(&self, network: &WifiNetwork) -> Result<WantedProfile, ConfigError> {
        let target = ConfigTarget::wifi(network);
        let profile = self.config(&target).profile()?;
        let is_chosen = self.saved.contains_key(&target);
        Ok(WantedProfile {
            elsewhere: (!is_chosen)
                .then(|| self.adapter_with_settings(network))
                .flatten(),
            ..self.wanted(target, profile, is_chosen)
        })
    }

    /// What was saved and has to be applied at once, if anything.
    pub(super) fn to_apply(&self) -> Option<WantedProfile> {
        let saved = self.just_saved.as_ref()?;
        let profile = saved.config.profile().ok()?;
        Some(WantedProfile {
            connected: saved.connected.clone(),
            ..self.wanted(saved.target.clone(), profile, true)
        })
    }

    fn wanted(&self, target: ConfigTarget, profile: Profile, is_chosen: bool) -> WantedProfile {
        let kept = self.kept.get(&target);
        let is_uncertain =
            !is_chosen && matches!(kept, Some(None)) && profile == Profile::default();
        WantedProfile {
            is_uncertain,
            may_replace: is_chosen && kept.is_none() && profile == Profile::default(),
            is_changed: match kept {
                Some(kept) => !is_uncertain && kept.as_ref() != Some(&profile),
                None => profile != Profile::default(),
            },
            kept: kept.cloned().flatten(),
            connected: None,
            elsewhere: None,
            is_chosen,
            profile,
            target,
        }
    }

    /// An adapter other than that of `network` with settings for a network of that name.
    fn adapter_with_settings(&self, network: &WifiNetwork) -> Option<String> {
        self.saved.iter().find_map(|(target, config)| {
            let ConfigTarget::Wifi { interface, ssid } = target else {
                return None;
            };
            let is_other = *ssid == network.ssid_bytes
                && *interface != network.objects.interface
                && config.profile().ok()? != Profile::default();
            is_other.then(|| interface.clone())
        })
    }

    /// Saves a profile that is not in use before the network is connected again.
    pub(super) fn save(&mut self, target: ConfigTarget, config: WifiConfig) {
        self.touch(&target);
        self.saved.insert(target, config);
    }

    /// Holds a profile that is saved only if it is kept.
    pub(super) fn save_once_kept(&mut self, profile: SavedProfile) {
        self.just_saved = Some(profile);
    }

    /// The action has ended, so what was not kept by now is not saved.
    pub(super) fn drop_unkept(&mut self) {
        self.just_saved = None;
    }

    /// See [`crate::event::BackendEvent::ProfileKept`].
    pub(super) fn keep(&mut self, target: ConfigTarget, profile: Option<Profile>) {
        self.touch(&target);
        if profile.is_some()
            && let Some(saved) = self.just_saved.take_if(|saved| saved.target == target)
        {
            self.saved.insert(target.clone(), saved.config);
        }
        self.kept.insert(target, profile);
    }

    /// See [`crate::event::BackendEvent::ProfileRemoved`].
    pub(super) fn remove(&mut self, target: &ConfigTarget) {
        self.touch(target);
        self.kept.remove(target);
    }

    /// See [`crate::event::BackendEvent::ProfileUnconfirmed`].
    pub(super) fn unconfirm(&mut self, target: ConfigTarget) {
        self.touch(&target);
        if let Some(saved) = self
            .just_saved
            .take_if(|saved| saved.target == target && saved.connected.is_some())
        {
            self.saved.insert(target.clone(), saved.config);
        }
        self.kept.insert(target, None);
    }

    /// See [`crate::event::BackendEvent::NetworkForgotten`].
    pub(super) fn forget(
        &mut self,
        ssid: Vec<u8>,
        interface: Option<String>,
        uncertain: Vec<String>,
    ) {
        if let Some(touched) = &mut self.touched {
            touched.forgotten.push((ssid.clone(), interface.clone()));
        }
        let is_gone = |target: &ConfigTarget| is_forgotten(target, &ssid, &interface);
        self.saved.retain(|target, _| !is_gone(target));
        self.kept.retain(|target, _| !is_gone(target));
        for interface in uncertain {
            let ssid = ssid.clone();
            self.kept
                .insert(ConfigTarget::Wifi { interface, ssid }, None);
        }
    }

    /// Whether the profiles on disk have not been read yet.
    pub(super) fn is_unread(&self) -> bool {
        self.touched.is_some()
    }

    /// Takes the profiles that were kept before netui was started, unless the user has done
    /// something for the same target since. Only the first time. Returns the notes to log.
    pub(super) fn read(&mut self, found: Vec<StoredProfile>, notes: Vec<String>) -> Vec<String> {
        let Some(touched) = self.touched.take() else {
            return Vec::new();
        };
        for StoredProfile {
            target,
            profile,
            config,
        } in found
        {
            if touched.has(&target) {
                continue;
            }
            self.saved.insert(target.clone(), config);
            self.kept.insert(target, Some(profile));
        }
        notes
    }

    /// Remembers that the user has done something for `target`, which the profiles on disk must
    /// not overwrite. Only until they are read.
    fn touch(&mut self, target: &ConfigTarget) {
        if let Some(touched) = &mut self.touched {
            touched.targets.insert(target.clone());
        }
    }
}

fn default_wifi_config(ssid: &str) -> WifiConfig {
    if ssid.eq_ignore_ascii_case("eduroam") {
        WifiConfig {
            dns_over_tls: crate::backend::DnsOverTlsMode::Off,
            ..WifiConfig::default()
        }
    } else {
        WifiConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use netui_helper::Profile;

    use super::{Profiles, SavedProfile};
    use crate::{
        backend::DnsOverTlsMode,
        event::StoredProfile,
        model::{ConfigTarget, WifiConfig},
    };

    fn wifi(interface: &str, ssid: &str) -> ConfigTarget {
        ConfigTarget::Wifi {
            interface: interface.into(),
            ssid: ssid.into(),
        }
    }

    fn strict() -> WifiConfig {
        WifiConfig {
            dns_over_tls: DnsOverTlsMode::Strict,
            ..WifiConfig::default()
        }
    }

    fn stored(target: ConfigTarget) -> StoredProfile {
        StoredProfile {
            target,
            profile: strict().profile().unwrap(),
            config: strict(),
        }
    }

    fn just_saved(target: ConfigTarget) -> SavedProfile {
        SavedProfile {
            target,
            config: strict(),
            connected: None,
        }
    }

    #[test]
    fn read_profiles_do_not_replace_what_the_user_has_done() {
        let [saved, kept, removed, unconfirmed, forgotten, untouched] = [
            "saved",
            "kept",
            "removed",
            "unconfirmed",
            "forgotten",
            "untouched",
        ]
        .map(|ssid| wifi("wlan0", ssid));
        let mut profiles = Profiles::default();
        profiles.save(saved.clone(), WifiConfig::default());
        profiles.keep(kept.clone(), Some(Profile::default()));
        profiles.remove(&removed);
        profiles.unconfirm(unconfirmed.clone());
        profiles.forget(b"forgotten".to_vec(), None, Vec::new());
        assert!(profiles.is_unread());

        let found = [
            &saved,
            &kept,
            &removed,
            &unconfirmed,
            &forgotten,
            &untouched,
        ]
        .map(|target| stored(target.clone()));
        let notes = profiles.read(found.into(), vec!["a note".into()]);

        assert!(!profiles.is_unread());
        assert_eq!(notes, ["a note"]);
        assert_eq!(profiles.config(&saved), WifiConfig::default());
        assert_eq!(profiles.kept.get(&kept), Some(&Some(Profile::default())));
        assert_eq!(profiles.kept.get(&removed), None);
        assert_eq!(profiles.kept.get(&unconfirmed), Some(&None));
        assert_eq!(profiles.kept.get(&forgotten), None);
        for target in [&kept, &removed, &unconfirmed, &forgotten] {
            assert_eq!(profiles.config(target), WifiConfig::default(), "{target:?}");
        }
        assert_eq!(profiles.config(&untouched), strict());
        assert_eq!(
            profiles.kept.get(&untouched),
            Some(&Some(strict().profile().unwrap()))
        );
    }

    #[test]
    fn profiles_are_read_only_once() {
        let target = wifi("wlan0", "home");
        let mut profiles = Profiles::default();
        profiles.read(Vec::new(), Vec::new());

        let notes = profiles.read(vec![stored(target.clone())], vec!["a note".into()]);

        assert!(notes.is_empty());
        assert_eq!(profiles.config(&target), WifiConfig::default());
        assert_eq!(profiles.kept.get(&target), None);
    }

    #[test]
    fn a_kept_profile_saves_what_was_just_saved_for_its_target() {
        let target = wifi("wlan0", "home");
        let other = wifi("wlan1", "home");
        let profile = strict().profile().unwrap();
        let mut profiles = Profiles::default();
        profiles.save_once_kept(just_saved(target.clone()));

        profiles.keep(other.clone(), Some(profile.clone()));
        profiles.keep(target.clone(), None);
        assert_eq!(profiles.config(&other), WifiConfig::default());
        assert_eq!(profiles.config(&target), WifiConfig::default());
        assert_eq!(profiles.kept.get(&target), Some(&None));

        profiles.keep(target.clone(), Some(profile.clone()));
        assert_eq!(profiles.config(&target), strict());
        assert_eq!(profiles.kept.get(&target), Some(&Some(profile)));
        assert!(profiles.to_apply().is_none());
    }

    #[test]
    fn forgetting_a_network_drops_its_profiles_on_the_adapters_it_names() {
        let targets = [
            wifi("wlan0", "home"),
            wifi("wlan1", "home"),
            wifi("wlan0", "work"),
        ];
        let kept = Some(strict().profile().unwrap());

        for (interface, gone) in [
            (Some("wlan0"), [true, false, false]),
            (None, [true, true, false]),
        ] {
            let mut profiles = Profiles::default();
            profiles.read(targets.clone().map(stored).into(), Vec::new());

            profiles.forget(b"home".to_vec(), interface.map(String::from), Vec::new());

            for (target, gone) in targets.iter().zip(gone) {
                let config = if gone {
                    WifiConfig::default()
                } else {
                    strict()
                };
                assert_eq!(profiles.config(target), config, "{target:?}");
                assert_eq!(
                    profiles.kept.get(target),
                    (!gone).then_some(&kept),
                    "{target:?}"
                );
            }
        }
    }

    #[test]
    fn a_forgotten_network_is_uncertain_where_its_undo_may_have_failed() {
        let target = wifi("wlan1", "home");
        let mut profiles = Profiles::default();
        profiles.read(vec![stored(target.clone())], Vec::new());

        profiles.forget(b"home".to_vec(), None, vec!["wlan1".into()]);

        assert_eq!(profiles.config(&target), WifiConfig::default());
        assert_eq!(profiles.kept.get(&target), Some(&None));
    }
}
