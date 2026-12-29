use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    net::Ipv4Addr,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU32, Ordering},
};

use proptest::prelude::*;

use super::{Error, Names, OwnFile, Store, Unread, file_name, link_of_file};
use crate::{
    DnsOverTlsMode, DnsServers, InterfaceName, Link, Profile, Ssid, StaticAddress,
    dir::stop,
    file::{self, Base, Dhcp},
    strategies::{config, link, text},
};

const HOME: &str = "00-netui-wifi-486f6d65-wlan0.network";
const HOME_DIRECTORY: &str = "00-netui-wifi-486f6d65-wlan0.network.d";
const HOME_SWAP: &str = "00-netui-wifi-486f6d65-wlan0.network.d.swap";

/// A directory of our own in place of networkd's, and one for the user's files.
struct Directories {
    root: PathBuf,
}

impl Directories {
    fn new() -> Self {
        static CREATED: AtomicU32 = AtomicU32::new(0);
        // `Store::open` refuses links in the path.
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        let root = temporary.join(format!(
            "netui-store-{}-{}",
            std::process::id(),
            CREATED.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let directories = Self { root };
        for (directory, file) in [("network", None), ("own", Some("20-wifi.network"))] {
            let path = directories.root.join(directory);
            fs::create_dir(&path).unwrap();
            set_mode(&path, 0o755);
            if let Some(file) = file {
                fs::write(path.join(file), "[Match]\nType=wlan\n").unwrap();
            }
        }
        directories
    }

    fn network(&self) -> PathBuf {
        self.root.join("network")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.network().join(name)
    }

    fn open(&self) -> Store {
        Store::open(&self.network()).unwrap()
    }

    fn own_file(&self) -> OwnFile {
        OwnFile {
            path: self.root.join("own/20-wifi.network"),
            drop_ins: Vec::new(),
            base: Base {
                dhcp: Dhcp::Yes,
                route_metric: None,
            },
        }
    }

    fn apply(&self, store: &mut Store, profile: &Profile) -> Result<(), Error> {
        store.apply(&home(), profile, &self.own_file())
    }

    /// Has `profile` in use and kept, and nothing left over.
    fn with_kept(profile: &Profile) -> Self {
        let directories = Self::new();
        let mut store = directories.open();
        directories.apply(&mut store, profile).unwrap();
        store.keep(&home()).unwrap();
        directories
    }

    /// Everything in networkd's directory, without following links.
    fn tree(&self) -> BTreeMap<String, String> {
        let mut tree = BTreeMap::new();
        add_to_tree(&self.network(), "", &mut tree);
        tree
    }

    /// What networkd would load: for each file its text and that of its drop-ins, in order.
    fn loaded(&self) -> Loaded {
        names_in(&self.network())
            .into_iter()
            .filter(|name| name.ends_with(".network"))
            .map(|name| {
                let directory = self.at(&format!("{name}.d"));
                let drop_ins = names_in(&directory)
                    .into_iter()
                    .filter(|drop_in| drop_in.ends_with(".conf"))
                    .map(|drop_in| fs::read_to_string(directory.join(drop_in)).unwrap());
                let mut texts = vec![fs::read_to_string(self.at(&name)).unwrap()];
                texts.extend(drop_ins);
                (name, texts)
            })
            .collect()
    }
}

type Loaded = BTreeMap<String, Vec<String>>;

impl Drop for Directories {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn names_in(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn add_to_tree(directory: &Path, prefix: &str, tree: &mut BTreeMap<String, String>) {
    for name in names_in(directory) {
        let path = directory.join(&name);
        let metadata = fs::symlink_metadata(&path).unwrap();
        let mode = metadata.permissions().mode() & 0o7777;
        let name = format!("{prefix}{name}");
        if metadata.is_symlink() {
            let target = fs::read_link(&path).unwrap();
            tree.insert(name, format!("-> {}", target.display()));
        } else if metadata.is_dir() {
            tree.insert(name.clone(), format!("directory {mode:o}"));
            add_to_tree(&path, &format!("{name}/"), tree);
        } else {
            let text = fs::read_to_string(&path).unwrap();
            tree.insert(name, format!("file {mode:o}\n{text}"));
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn wifi(ssid: &str) -> Link {
    Link::Wifi {
        interface: InterfaceName::new("wlan0").unwrap(),
        ssid: Ssid::new(ssid.as_bytes()).expect(ssid),
    }
}

fn home() -> Link {
    wifi("Home")
}

fn ethernet(interface: &str) -> Link {
    Link::Ethernet {
        interface: InterfaceName::new(interface).expect(interface),
    }
}

fn profile(dns_server: &str) -> Profile {
    Profile {
        address: Some(
            StaticAddress::new(
                "192.0.2.10".parse().unwrap(),
                24,
                "192.0.2.1".parse().unwrap(),
            )
            .unwrap(),
        ),
        dns_servers: DnsServers::new(vec![dns_server.parse().unwrap()]).unwrap(),
        dns_over_tls: DnsOverTlsMode::Strict,
    }
}

fn old() -> Profile {
    profile("9.9.9.9")
}

fn new() -> Profile {
    profile("149.112.112.112")
}

// ---------------------------------------------------------------------------
// Applying, keeping, undoing and removing
// ---------------------------------------------------------------------------

#[test]
fn a_kept_profile_has_the_files_of_the_design() {
    let directories = Directories::new();
    let mut store = directories.open();
    let own = OwnFile {
        path: "/etc/systemd/network/99-wireless-client-dhcp.network".into(),
        drop_ins: vec![
            "/run/systemd/network/99-wireless-client-dhcp.network.d/zz.conf".into(),
            "/etc/systemd/network/99-wireless-client-dhcp.network.d/privacy.conf".into(),
        ],
        base: directories.own_file().base,
    };

    store.apply(&home(), &old(), &own).unwrap();
    store.keep(&home()).unwrap();

    let text = file::write(&home(), &old(), own.base);
    let expected = [
        ("", format!("-> {HOME_DIRECTORY}/base")),
        (".d", "directory 755".into()),
        (
            ".d/10-privacy.conf",
            "-> /etc/systemd/network/99-wireless-client-dhcp.network.d/privacy.conf".into(),
        ),
        (
            ".d/10-zz.conf",
            "-> /run/systemd/network/99-wireless-client-dhcp.network.d/zz.conf".into(),
        ),
        (".d/99-netui.conf", format!("file 644\n{text}")),
        (
            ".d/base",
            "-> /etc/systemd/network/99-wireless-client-dhcp.network".into(),
        ),
    ];
    let expected: BTreeMap<_, _> = expected
        .into_iter()
        .map(|(end, content)| (format!("{HOME}{end}"), content))
        .collect();
    assert_eq!(directories.tree(), expected);
    // By which netui recognizes it.
    assert_eq!(file_name(&home()), HOME);
    assert_eq!(link_of_file(HOME), Some(home()));
}

/// networkd does not run as root and has to read everything. The umask belongs to the whole
/// process, so the test above runs again in one of its own.
#[test]
fn the_umask_does_not_change_who_can_read_the_files() {
    let test = "store::tests::a_kept_profile_has_the_files_of_the_design";
    let output = Command::new("/bin/sh")
        .args(["-c", "umask 0077 && exec \"$0\" --exact \"$1\""])
        .arg(std::env::current_exe().unwrap())
        .arg(test)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
}

#[test]
fn a_new_version_is_in_use_before_it_is_kept() {
    let directories = Directories::with_kept(&old());
    let before = directories.tree();
    let mut store = directories.open();

    directories.apply(&mut store, &new()).unwrap();
    let loaded = directories.loaded();
    assert_eq!(
        loaded[HOME],
        [
            "[Match]\nType=wlan\n".to_owned(),
            file::write(&home(), &new(), directories.own_file().base)
        ]
    );
    // The old version waits in the other directory.
    for name in ["base", "99-netui.conf"] {
        assert_eq!(
            directories.tree()[&format!("{HOME_SWAP}/{name}")],
            before[&format!("{HOME_DIRECTORY}/{name}")]
        );
    }

    store.keep(&home()).unwrap();
    assert_eq!(directories.loaded(), loaded);
    let fresh = Directories::new();
    let mut store = fresh.open();
    store
        .apply(&home(), &new(), &directories.own_file())
        .unwrap();
    store.keep(&home()).unwrap();
    assert_eq!(directories.tree(), fresh.tree());
}

#[test]
fn undoing_brings_back_the_version_before() {
    let directories = Directories::with_kept(&old());
    let before = directories.tree();
    let mut store = directories.open();

    directories.apply(&mut store, &new()).unwrap();
    store.undo(&home()).unwrap();
    store.clean_up().unwrap();

    assert_eq!(directories.tree(), before);
}

#[test]
fn undoing_the_first_version_leaves_nothing() {
    let directories = Directories::new();
    let mut store = directories.open();

    directories.apply(&mut store, &new()).unwrap();
    store.undo(&home()).unwrap();
    assert!(directories.loaded().is_empty());

    store.clean_up().unwrap();
    assert!(directories.tree().is_empty());
}

#[test]
fn removing_a_profile_leaves_the_others() {
    let directories = Directories::with_kept(&old());
    let only_home = directories.tree();
    let mut store = directories.open();
    let cable = ethernet("enp34s0");
    store
        .apply(&cable, &new(), &directories.own_file())
        .unwrap();
    store.keep(&cable).unwrap();

    assert!(store.remove(&cable).unwrap());
    store.clean_up().unwrap();
    assert_eq!(directories.tree(), only_home);

    assert!(!store.remove(&cable).unwrap());
    assert!(store.remove(&home()).unwrap());
    store.clean_up().unwrap();
    assert!(directories.tree().is_empty());
}

#[test]
fn a_change_has_to_be_kept_or_undone_before_the_next() {
    let directories = Directories::with_kept(&old());
    let mut store = directories.open();
    for result in [store.keep(&home()), store.undo(&home())] {
        assert!(matches!(result, Err(Error::NothingToKeep)));
    }

    directories.apply(&mut store, &new()).unwrap();
    let waiting = directories.tree();
    assert!(matches!(
        directories.apply(&mut store, &old()),
        Err(Error::NotKeptYet)
    ));
    assert!(matches!(store.remove(&home()), Err(Error::NotKeptYet)));
    // Another profile's change was loaded. This one can still be undone.
    store.clean_up().unwrap();
    assert_eq!(directories.tree(), waiting);
}

#[test]
fn a_change_that_fails_leaves_everything_as_it_was() {
    for directories in [Directories::new(), Directories::with_kept(&old())] {
        let before = directories.tree();
        let mut store = directories.open();
        let twice = OwnFile {
            drop_ins: vec!["/etc/a.conf".into(), "/run/a.conf".into()],
            ..directories.own_file()
        };

        let error = store.apply(&home(), &new(), &twice).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Cannot create 10-a.conf: File exists (os error 17)"
        );
        assert_eq!(directories.tree(), before);
    }
}

#[test]
fn a_change_that_fails_does_not_hide_a_removal_that_was_not_loaded() {
    let directories = Directories::with_kept(&old());
    let mut store = directories.open();
    assert!(store.remove(&home()).unwrap());

    let twice = OwnFile {
        drop_ins: vec!["/etc/a.conf".into(), "/run/a.conf".into()],
        ..directories.own_file()
    };
    assert!(store.apply(&home(), &new(), &twice).is_err());

    assert!(directories.loaded().is_empty());
    assert!(store.recover().unwrap().must_reload());
}

// ---------------------------------------------------------------------------
// Stopping after every single change
// ---------------------------------------------------------------------------

/// Something to interrupt, and what networkd has loaded when it starts.
struct Interrupted {
    name: &'static str,
    prepare: fn() -> (Directories, Loaded),
    work: fn(&Directories, &mut Store) -> Result<(), Error>,
}

fn prepared(kept: Option<Profile>, tried: Option<Profile>) -> (Directories, Loaded) {
    let directories = kept
        .as_ref()
        .map_or_else(Directories::new, Directories::with_kept);
    if let Some(tried) = tried {
        directories.apply(&mut directories.open(), &tried).unwrap();
    }
    let loaded = directories.loaded();
    (directories, loaded)
}

const INTERRUPTED: [Interrupted; 13] = [
    Interrupted {
        name: "apply the first version",
        prepare: || prepared(None, None),
        work: |directories, store| directories.apply(store, &new()),
    },
    Interrupted {
        name: "apply another version",
        prepare: || prepared(Some(old()), None),
        work: |directories, store| directories.apply(store, &new()),
    },
    Interrupted {
        name: "keep the first version",
        prepare: || prepared(None, Some(new())),
        work: |_, store| store.keep(&home()),
    },
    Interrupted {
        name: "keep another version",
        prepare: || prepared(Some(old()), Some(new())),
        work: |_, store| store.keep(&home()),
    },
    Interrupted {
        name: "undo the first version",
        prepare: || prepared(None, Some(new())),
        work: |_, store| store.undo(&home()),
    },
    Interrupted {
        name: "undo another version",
        prepare: || prepared(Some(old()), Some(new())),
        work: |_, store| store.undo(&home()),
    },
    Interrupted {
        name: "remove",
        prepare: || prepared(Some(old()), None),
        work: |_, store| store.remove(&home()).map(drop),
    },
    Interrupted {
        name: "remove with an old version that is left",
        prepare: || {
            let (directories, loaded) = prepared(Some(old()), Some(new()));
            let (kept, _) = stop::after(1, || directories.open().keep(&home()));
            kept.unwrap();
            (directories, loaded)
        },
        work: |_, store| store.remove(&home()).map(drop),
    },
    Interrupted {
        name: "remove after a removal that failed halfway",
        prepare: || {
            let (directories, loaded) = prepared(Some(old()), None);
            let (removed, _) = stop::after(1, || directories.open().remove(&home()));
            removed.unwrap_err();
            (directories, loaded)
        },
        work: |_, store| store.remove(&home()).map(drop),
    },
    Interrupted {
        name: "clean up after undoing the first version",
        prepare: || {
            let (directories, _) = prepared(None, Some(new()));
            directories.open().undo(&home()).unwrap();
            (directories, Loaded::new())
        },
        work: |_, store| store.clean_up(),
    },
    Interrupted {
        name: "clean up after undoing another version",
        prepare: || {
            let (directories, _) = prepared(Some(old()), Some(new()));
            directories.open().undo(&home()).unwrap();
            let loaded = directories.loaded();
            (directories, loaded)
        },
        work: |_, store| store.clean_up(),
    },
    Interrupted {
        name: "apply after a removal that was not loaded",
        prepare: || {
            let (directories, loaded) = prepared(Some(old()), None);
            directories.open().remove(&home()).unwrap();
            (directories, loaded)
        },
        work: |directories, store| directories.apply(store, &new()),
    },
    Interrupted {
        name: "apply after undoing a version, which was not loaded",
        prepare: || {
            let (directories, loaded) = prepared(Some(old()), Some(new()));
            directories.open().undo(&home()).unwrap();
            (directories, loaded)
        },
        work: |directories, store| directories.apply(store, &old()),
    },
];

/// Whether the version in use is one that would be undone.
fn is_on_trial(directories: &Directories) -> bool {
    directories.at(HOME_DIRECTORY).join("not-kept").exists()
}

/// Wherever a change is stopped, and wherever the recovery after it is stopped too: networkd
/// never finds a part of a version, the last kept version comes back, and networkd is told if
/// it may have loaded something else. The same goes for a recovery or a removal that fails there
/// and goes on.
#[test]
fn every_change_can_be_stopped_anywhere() {
    for case in INTERRUPTED {
        let (directories, _) = (case.prepare)();
        directories.open().recover().unwrap();
        let kept = directories.loaded();

        let (directories, _) = (case.prepare)();
        let start = directories.loaded();
        (case.work)(&directories, &mut directories.open()).unwrap();
        let end = directories.loaded();

        let mut changes = 0;
        while stop_and_recover(&case, changes, [&start, &end], &kept) {
            changes += 1;
        }
        assert!(changes > 0, "{}", case.name);
    }
}

/// Returns whether the work was stopped, and not done by then.
fn stop_and_recover(
    case: &Interrupted,
    changes: usize,
    versions: [&Loaded; 2],
    kept: &Loaded,
) -> bool {
    for recovery_changes in 0.. {
        let context = format!(
            "{}, stopped after {changes}, recovery after {recovery_changes}",
            case.name
        );
        let (directories, networkd) = (case.prepare)();

        let (result, is_work_stopped) = stop::after(changes, || {
            (case.work)(&directories, &mut directories.open())
        });
        let stopped = directories.loaded();
        assert!(versions.contains(&&stopped), "{context}: {stopped:?}");
        // Then networkd is told right away, and not only after the next recovery.
        let is_half_removed =
            case.name.starts_with("remove") && result.is_err() && stopped.is_empty();
        assert_eq!(
            matches!(result, Err(Error::Leftovers(_))),
            is_half_removed,
            "{context}: {result:?}"
        );
        let expected = if is_on_trial(&directories) {
            kept
        } else {
            &stopped
        };

        let (recovery, is_recovery_stopped) =
            stop::after(recovery_changes, || directories.open().recover());
        let halfway = directories.loaded();
        assert!([&stopped, expected].contains(&&halfway), "{context}");
        let must_reload = recovery.unwrap().must_reload();
        if is_on_trial(&directories) && !halfway.is_empty() {
            // networkd may not have loaded this version yet, and it was not kept.
            assert!(!must_reload, "{context}: networkd is told too early");
        } else {
            assert!(
                must_reload || &networkd == expected,
                "{context}: networkd is not told halfway"
            );
        }

        let mut store = directories.open();
        let recovery = store.recover().unwrap();
        assert!(recovery.failures.is_empty(), "{context}");
        assert_eq!(&directories.loaded(), expected, "{context}");
        assert!(
            recovery.must_reload() || &networkd == expected,
            "{context}: networkd is not told"
        );

        store.clean_up().unwrap();
        let left = names_in(&directories.network());
        if expected.is_empty() {
            assert!(left.is_empty(), "{context}: {left:?}");
        } else {
            assert_eq!(left, [HOME, HOME_DIRECTORY], "{context}");
        }
        assert!(!is_on_trial(&directories), "{context}");
        assert!(!store.recover().unwrap().must_reload(), "{context}");

        if !is_recovery_stopped {
            return is_work_stopped;
        }
    }
    unreachable!()
}

#[test]
fn recovery_covers_every_profile_and_nothing_else() {
    let directories = Directories::with_kept(&old());
    let mut store = directories.open();
    let own = directories.own_file();
    // The user's files, and names that only look like netui's.
    for name in [
        "10-lan.network",
        "00-netui-wifi-486F6D65-wlan0.network.d.swap",
        "00-netui-wifi-486f6d6-wlan0.network.d.swap",
        "00-netui-wifi-+f-wlan0.network.d.swap",
        "00-netui-wifi-0a-wlan0.network.d.swap",
        "00-netui-wifi--wlan0.network.d.swap",
        "00-netui-ether-all.network.d.swap",
        "00-netui-ether-lan 1.network",
        "00-netui-other-wlan0.network",
        "00-netui-.network",
    ] {
        fs::write(directories.at(name), "").unwrap();
    }
    let before = directories.tree();

    store.apply(&home(), &new(), &own).unwrap();
    for link in [wifi("Other"), wifi("a/../../b"), ethernet("a.network.d")] {
        store.apply(&link, &new(), &own).unwrap();
    }
    drop(store);

    let mut store = directories.open();
    let recovery = store.recover().unwrap();
    assert!(recovery.must_reload());
    assert!(recovery.failures.is_empty());
    store.clean_up().unwrap();
    assert_eq!(directories.tree(), before);
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

#[test]
fn every_name_leads_back_to_its_link() {
    for link in [
        home(),
        wifi("../../etc/shadow"),
        wifi("-"),
        wifi(&"\u{1f4a9}".repeat(8)),
        ethernet("enp34s0"),
        ethernet("a-b"),
        ethernet("..."),
        ethernet("a.network"),
        ethernet("a.network.d"),
    ] {
        let names = Names::new(&link);
        for name in [names.file, names.directory, names.swap] {
            assert!(!name.contains('/') && name.len() < 255, "{name}");
            assert_eq!(Names::link_of(&name), Some(link.clone()), "{name}");
            let is_file = name == file_name(&link);
            assert_eq!(link_of_file(&name), is_file.then(|| link.clone()), "{name}");
        }
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_names_of_any_link_lead_back_to_it(link in link()) {
        let names = Names::new(&link);
        for name in [names.file, names.directory, names.swap] {
            prop_assert!(!name.contains(['/', '\0']) && name.len() <= 255, "{}", name);
            let found = Names::link_of(&name);
            prop_assert_eq!(found.as_ref(), Some(&link), "{}", name);
        }
    }

    /// Whatever else is in the directory.
    #[test]
    fn a_name_that_leads_to_a_link_is_one_that_it_has(
        name in prop_oneof![
            "00-netui-wifi-([46][0-9a-fA-F]){1,3}-[a-z]{1,4}[.]network",
            "00-netui-(wifi|ether|)-[0-9a-fA-F-]{0,8}-?[a-z0-9.-]{0,6}[.]network([.]d([.]swap)?)?",
            text(20).prop_map(|text| format!("00-netui-{text}.network")),
        ],
    ) {
        if let Some(link) = Names::link_of(&name) {
            let names = Names::new(&link);
            prop_assert!([names.file, names.directory, names.swap].contains(&name), "{}", name);
        }
    }
}

#[test]
fn other_spellings_of_a_name_belong_to_no_link() {
    let directories = Directories::with_kept(&old());
    let store = directories.open();
    assert!(store.base_of(HOME).unwrap().is_some());

    for name in [
        "00-netui-wifi-486F6D65-wlan0.network",
        "00-netui-wifi-486f6D65-wlan0.network",
        // These two would end in a control character.
        "00-netui-wifi-486f6d6-wlan0.network",
        "00-netui-wifi-+f-wlan0.network",
        "00-netui-wifi--wlan0.network",
        "00-netui-Wifi-486f6d65-wlan0.network",
        "00-netui-wifi-486f6d65-wlan0.network ",
        "00-NETUI-wifi-486f6d65-wlan0.network",
    ] {
        assert_eq!(Names::link_of(name), None, "{name}");
        assert_eq!(link_of_file(name), None, "{name}");
        assert_eq!(store.base_of(name).unwrap(), None, "{name}");
    }
}

// ---------------------------------------------------------------------------
// Links and other things in the way
// ---------------------------------------------------------------------------

/// A directory outside of networkd's that has to stay as it is.
fn victim(directories: &Directories) -> PathBuf {
    let victim = directories.root.join("victim");
    fs::create_dir(&victim).unwrap();
    set_mode(&victim, 0o755);
    fs::write(victim.join("99-netui.conf"), "mine").unwrap();
    fs::write(victim.join("not-kept"), "mine").unwrap();
    victim
}

fn assert_untouched(victim: &Path) {
    assert_eq!(names_in(victim), ["99-netui.conf", "not-kept"]);
    for name in names_in(victim) {
        assert_eq!(fs::read_to_string(victim.join(name)).unwrap(), "mine");
    }
}

#[test]
fn a_link_in_place_of_any_name_is_refused() {
    for name in [HOME, HOME_DIRECTORY, HOME_SWAP] {
        for target in ["victim", "victim/99-netui.conf", "victim/new"] {
            let directories = Directories::new();
            let victim = victim(&directories);
            symlink(directories.root.join(target), directories.at(name)).unwrap();
            let before = directories.tree();
            let mut store = directories.open();

            let error = directories.apply(&mut store, &new()).unwrap_err();
            assert!(
                matches!(&error, Error::Untrusted { name: refused, .. } if refused == name),
                "{name} -> {target}: {error}"
            );
            assert!(store.remove(&home()).is_err());
            assert!(store.keep(&home()).is_err());
            assert!(store.undo(&home()).is_err());
            assert!(store.clean_up().is_err());
            assert_eq!(store.recover().unwrap().failures.len(), 1);

            assert_eq!(directories.tree(), before, "{name} -> {target}");
            assert_untouched(&victim);
        }
    }
}

#[test]
fn files_of_others_are_not_replaced() {
    for name in [HOME, HOME_DIRECTORY, HOME_SWAP] {
        let directories = Directories::new();
        fs::write(directories.at(name), "mine").unwrap();
        let before = directories.tree();
        let mut store = directories.open();

        assert!(directories.apply(&mut store, &new()).is_err(), "{name}");
        assert!(store.remove(&home()).is_err(), "{name}");
        assert_eq!(directories.tree(), before, "{name}");
    }
}

/// The store clears its names first, so this is what is left if something appears in between.
#[test]
fn nothing_that_exists_is_overwritten() {
    let directories = Directories::new();
    let victim = victim(&directories);
    fs::write(directories.at("file"), "mine").unwrap();
    symlink(victim.join("not-kept"), directories.at("link")).unwrap();
    symlink(victim.join("new"), directories.at("dangling")).unwrap();
    let before = directories.tree();
    let store = directories.open();

    for name in ["file", "link", "dangling"] {
        assert!(store.directory.create_file(name, "new").is_err(), "{name}");
        assert!(store.directory.create_directory(name).is_err(), "{name}");
        assert!(
            store.directory.create_link(name, Path::new("new")).is_err(),
            "{name}"
        );
        assert!(store.directory.rename("file", name).is_err(), "{name}");
    }
    assert_eq!(directories.tree(), before);
    assert_untouched(&victim);
}

#[test]
fn links_within_a_version_are_removed_but_not_followed() {
    let directories = Directories::with_kept(&old());
    let victim = victim(&directories);
    let mut store = directories.open();
    for (name, target) in [
        ("99-netui.conf", "99-netui.conf"),
        ("base", "not-kept"),
        ("directory", ""),
    ] {
        let path = directories.at(HOME_DIRECTORY).join(name);
        let _ = fs::remove_file(&path);
        symlink(victim.join(target), path).unwrap();
    }

    directories.apply(&mut store, &new()).unwrap();
    store.keep(&home()).unwrap();
    assert_eq!(names_in(&directories.network()), [HOME, HOME_DIRECTORY]);
    assert_untouched(&victim);

    symlink(&victim, directories.at(HOME_DIRECTORY).join("directory")).unwrap();
    store.remove(&home()).unwrap();
    store.clean_up().unwrap();
    assert!(directories.tree().is_empty());
    assert_untouched(&victim);
}

#[test]
fn an_unfinished_version_with_links_is_not_written_through() {
    let directories = Directories::new();
    let victim = victim(&directories);
    let swap = directories.at(HOME_SWAP);
    fs::create_dir(&swap).unwrap();
    set_mode(&swap, 0o755);
    for name in ["99-netui.conf", "not-kept"] {
        symlink(victim.join(name), swap.join(name)).unwrap();
    }

    let mut store = directories.open();
    directories.apply(&mut store, &new()).unwrap();
    store.keep(&home()).unwrap();

    assert_untouched(&victim);
    assert_eq!(
        directories.tree()[&format!("{HOME_DIRECTORY}/99-netui.conf")],
        format!(
            "file 644\n{}",
            file::write(&home(), &new(), directories.own_file().base)
        )
    );
}

#[test]
fn one_profile_that_cannot_be_recovered_does_not_stop_the_others() {
    let directories = Directories::new();
    let mut store = directories.open();
    let own = directories.own_file();
    let links = [wifi("A"), home(), wifi("Z")];
    for link in &links {
        store.apply(link, &new(), &own).unwrap();
    }
    fs::remove_file(directories.at(HOME)).unwrap();
    fs::write(directories.at(HOME), "mine").unwrap();

    let recovery = store.recover().unwrap();
    assert!(recovery.must_reload());
    assert_eq!(
        recovery.failures[0].to_string(),
        format!("{HOME} cannot be used: netui did not create it")
    );
    assert_eq!(recovery.failures.len(), 1);
    assert!(store.clean_up().is_err());
    assert_eq!(names_in(&directories.network()), [HOME, HOME_DIRECTORY]);
}

// ---------------------------------------------------------------------------
// The directory itself
// ---------------------------------------------------------------------------

#[test]
fn a_directory_that_others_can_write_to_is_refused() {
    let directories = Directories::with_kept(&old());
    for mode in [0o775, 0o757, 0o1777] {
        set_mode(&directories.network(), mode);
        let error = Store::open(&directories.network()).err().unwrap();
        assert!(
            error.to_string().ends_with("other users can write to it"),
            "{mode:o}: {error}"
        );
    }
    set_mode(&directories.network(), 0o755);

    // The same goes for the directories of a profile.
    set_mode(&directories.at(HOME_DIRECTORY), 0o775);
    let before = directories.tree();
    assert!(directories.open().remove(&home()).is_err());
    assert_eq!(directories.tree(), before);
}

#[test]
fn a_directory_behind_a_link_is_refused() {
    let directories = Directories::new();
    let root = &directories.root;
    symlink(directories.network(), root.join("link")).unwrap();
    symlink(root, root.join("parent")).unwrap();

    for path in ["link", "link/", "parent/network"] {
        assert!(Store::open(&root.join(path)).is_err(), "{path}");
    }
    assert!(Store::open(&root.join("missing")).is_err());
    assert!(Store::open(&root.join("own/20-wifi.network")).is_err());
}

// ---------------------------------------------------------------------------
// Reading a profile without being the helper
// ---------------------------------------------------------------------------

fn read(directories: &Directories) -> Result<(Link, Profile), super::Unread> {
    super::read_kept(&directories.network(), HOME)
}

#[test]
fn a_kept_profile_is_read_back_with_its_link() {
    let directories = Directories::with_kept(&old());
    assert_eq!(read(&directories).unwrap(), (home(), old()));

    // Also while a newer version waits for the helper to be done with it.
    let (directories, _) = prepared(Some(old()), None);
    directories.apply(&mut directories.open(), &new()).unwrap();
    directories.open().keep(&home()).unwrap();
    assert_eq!(read(&directories).unwrap(), (home(), new()));
}

#[test]
fn a_version_on_trial_is_not_read() {
    let (directories, _) = prepared(None, Some(old()));
    assert!(matches!(read(&directories), Err(super::Unread::OnTrial)));

    // The version that was kept before is in `.swap`, and is not what networkd uses.
    let (directories, _) = prepared(Some(old()), Some(new()));
    assert!(matches!(read(&directories), Err(super::Unread::OnTrial)));

    // The undone version is in `.swap` until networkd has loaded the files, and what networkd
    // uses is not the files' to tell until then.
    directories.open().undo(&home()).unwrap();
    assert!(matches!(read(&directories), Err(super::Unread::Unsettled)));
    directories.open().clean_up().unwrap();
    assert_eq!(read(&directories).unwrap(), (home(), old()));
}

#[test]
fn only_a_profile_that_networkd_reads_is_read() {
    let directories = Directories::with_kept(&old());
    let other = directories.at("elsewhere");
    fs::write(&other, "").unwrap();
    for target in ["elsewhere", "../own/20-wifi.network", "/etc/passwd"] {
        fs::remove_file(directories.at(HOME)).unwrap();
        symlink(target, directories.at(HOME)).unwrap();
        assert!(read(&directories).is_err(), "{target}");
    }

    // A file in place of the link.
    fs::remove_file(directories.at(HOME)).unwrap();
    fs::write(directories.at(HOME), fs::read_to_string(&other).unwrap()).unwrap();
    assert!(read(&directories).is_err());

    // The link is gone, as in a removal that was interrupted.
    fs::remove_file(directories.at(HOME)).unwrap();
    assert!(matches!(read(&directories), Err(super::Unread::Gone)));
}

#[test]
fn a_name_that_is_no_profile_is_not_read() {
    let directories = Directories::with_kept(&old());
    for name in [HOME_DIRECTORY, HOME_SWAP, "20-wifi.network", "", "../x"] {
        let error = super::read_kept(&directories.network(), name).unwrap_err();
        assert!(matches!(error, super::Unread::NotProfile), "{name}");
    }
    assert!(super::read_kept(&directories.root.join("missing"), HOME).is_err());
}

#[test]
fn text_that_netui_did_not_write_is_not_read() {
    let directories = Directories::with_kept(&old());
    let text = directories.at(HOME_DIRECTORY).join("99-netui.conf");
    let written = fs::read_to_string(&text).unwrap();
    let other = file::write(
        &wifi("Cafe"),
        &old(),
        Base {
            dhcp: Dhcp::Yes,
            route_metric: None,
        },
    );
    let changed = [
        written.replace("DNS=9.9.9.9", "DNS=09.9.9.9"),
        format!("{written}[Link]\nMTUBytes=9000\n"),
        written.replace("DNSOverTLS=yes", "DNSOverTLS=opportunistic"),
        String::new(),
        "\u{0}".into(),
        // Valid, but for another network than the name says.
        other,
    ];
    for text_of in changed {
        fs::write(&text, text_of).unwrap();
        assert!(read(&directories).is_err());
    }
    fs::write(&text, [0xff, 0xfe]).unwrap();
    assert!(read(&directories).is_err());
}

#[test]
fn text_that_is_too_large_is_not_read() {
    let directories = Directories::with_kept(&old());
    let text = directories.at(HOME_DIRECTORY).join("99-netui.conf");
    let written = fs::read_to_string(&text).unwrap();
    fs::write(&text, format!("{written}{}", "#".repeat(1 << 20))).unwrap();
    assert!(matches!(read(&directories), Err(super::Unread::TooLarge)));
}

#[test]
fn the_longest_text_is_not_too_large() {
    let ip = |last| Ipv4Addr::new(192, 168, 199, last);
    let longest = Profile {
        address: Some(StaticAddress::new(ip(201), 24, ip(202)).unwrap()),
        dns_servers: DnsServers::new((201..=208).map(ip).collect()).unwrap(),
        dns_over_tls: DnsOverTlsMode::Strict,
    };
    let link = Link::Wifi {
        interface: InterfaceName::new("wlp0s20f3u1u4i5").unwrap(),
        // Each of these is written as five characters.
        ssid: Ssid::new(&[b'"'; 32]).unwrap(),
    };
    let base = Base {
        dhcp: Dhcp::Yes,
        route_metric: Some(u32::MAX),
    };
    let length = file::write(&link, &longest, base).len();
    assert!(length < 1000, "{length}");
}

/// Only root can change what is there, but netui must not follow a link to somewhere else.
#[test]
fn what_is_not_a_directory_is_not_read() {
    let directories = Directories::with_kept(&old());
    let directory = directories.at(HOME_DIRECTORY);
    fs::rename(&directory, directories.at("real")).unwrap();
    symlink("real", &directory).unwrap();
    let is_refused = || matches!(read(&directories), Err(super::Unread::Unexpected(_)));
    assert!(is_refused());

    fs::remove_file(&directory).unwrap();
    fs::write(&directory, "").unwrap();
    assert!(is_refused());
}

#[test]
fn text_that_is_not_a_plain_file_is_not_read() {
    let directories = Directories::with_kept(&old());
    let text = directories.at(HOME_DIRECTORY).join("99-netui.conf");
    let written = fs::read_to_string(&text).unwrap();
    fs::remove_file(&text).unwrap();
    fs::write(directories.at("real"), written).unwrap();
    symlink(directories.at("real"), &text).unwrap();
    assert!(matches!(
        read(&directories),
        Err(super::Unread::Unexpected(_))
    ));

    fs::remove_file(&text).unwrap();
    let fifo = Command::new("mkfifo").arg(&text).status().unwrap();
    assert!(fifo.success());
    assert!(matches!(
        read(&directories),
        Err(super::Unread::Unexpected(_))
    ));

    fs::remove_file(&text).unwrap();
    fs::create_dir(&text).unwrap();
    assert!(matches!(
        read(&directories),
        Err(super::Unread::Unexpected(_))
    ));
}

#[test]
fn a_profile_that_cannot_be_opened_is_not_read() {
    let directories = Directories::with_kept(&old());
    let text = directories.at(HOME_DIRECTORY).join("99-netui.conf");
    set_mode(&text, 0o000);
    // root can read anything.
    let can_read = fs::read(&text).is_ok();
    assert_eq!(read(&directories).is_ok(), can_read);
    set_mode(&text, 0o644);

    fs::remove_file(&text).unwrap();
    assert!(matches!(read(&directories), Err(super::Unread::Gone)));
    fs::remove_dir(directories.at(HOME_DIRECTORY).join("base")).ok();
    fs::remove_dir_all(directories.at(HOME_DIRECTORY)).unwrap();
    assert!(matches!(read(&directories), Err(super::Unread::Gone)));
}

thread_local! {
    /// Runs once in `read_kept`, after it has read the text.
    pub(super) static AFTER_TEXT: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

#[test]
fn a_leftover_version_is_not_counted_in_any_state() {
    // After a change that was kept, nothing is left.
    let (directories, _) = prepared(Some(old()), None);
    directories.apply(&mut directories.open(), &new()).unwrap();
    directories.open().keep(&home()).unwrap();
    assert!(!directories.at(HOME_SWAP).exists());

    for kept in [true, false] {
        fs::create_dir(directories.at(HOME_SWAP)).unwrap();
        if !kept {
            fs::write(directories.at(HOME_SWAP).join("not-kept"), "").unwrap();
        }
        assert!(matches!(read(&directories), Err(Unread::Unsettled)));
        fs::remove_dir_all(directories.at(HOME_SWAP)).unwrap();
    }
    assert_eq!(read(&directories).unwrap(), (home(), new()));
}

/// The helper reuses `.swap` for the next change: it empties the version first, so that the
/// version that was open loses `not-kept` before it loses its text.
#[test]
fn a_version_that_is_gone_from_its_name_while_it_is_read_is_not_counted() {
    let moves: [fn(&Path); 2] = [
        |network| fs::rename(network.join(HOME_DIRECTORY), network.join(HOME_SWAP)).unwrap(),
        |network| {
            fs::rename(network.join(HOME_DIRECTORY), network.join("moved")).unwrap();
            fs::create_dir(network.join(HOME_DIRECTORY)).unwrap();
        },
    ];
    for change in moves {
        let directories = Directories::with_kept(&old());
        let network = directories.network();
        AFTER_TEXT.set(Some(Box::new(move || change(&network))));

        let error = read(&directories).unwrap_err();

        assert!(matches!(error, Unread::Changed), "{error}");
    }
}
