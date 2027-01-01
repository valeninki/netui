//! Profiles that were kept before netui was started. netui reads them from networkd's directory
//! once, shows them in the editor and treats them as kept, as it does for those of its own
//! session.

use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    path::PathBuf,
    process::Command,
};

use crossterm::event::{Event, KeyCode, KeyEvent};
use netui_helper::{
    Link, Profile,
    file::{self, Base, Dhcp},
    store::{self, OwnFile, Store},
};

use super::{
    list_networks,
    mock_bus::{
        dns::{Setup, file_on, link_on},
        helper::Script,
        iwd::network,
    },
    session::{DEFAULTS, EVERYTHING, STRICT, Session, Settings, listed},
};
use crate::{
    Netui,
    app::App,
    backend::DnsOverTlsMode,
    event::BackendEvent,
    handle_terminal_event,
    model::{ConfigTarget, Ipv4Method, WifiConfig},
};

const SERVERS: Settings = Settings {
    dns_servers: "9.9.9.9",
    ..DEFAULTS
};

const OFF: Settings = Settings {
    dns_over_tls: DnsOverTlsMode::Off,
    ..DEFAULTS
};

const ETHERNET_IN_USE: &str =
    "Ethernet eth0, 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict in use on eth0";
const CONNECTED_IN_USE: &str =
    "Wi-Fi home, 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict in use on wlan3";
const JOINED_IN_USE: &str =
    "Connected to home, 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict in use on wlan3";
const OWN_FILE: &str = "/etc/systemd/network/20-wifi.network";
const HOME: &str = "home";

/// `home`, `cafe` and `eduroam` are in range, and `profile` of `home` was kept before netui was
/// started.
async fn home_with(profile: Settings) -> Session {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start(HOME, profile.profile());
    session.restart();
    session
}

async fn ethernet_with(profile: Settings) -> Session {
    let mut session = Session::with_ethernet(Setup::default(), Script::default()).await;
    session.dns.keep_before_start("", profile.profile());
    session.restart();
    session
}

/// `home` is connected, but not through this netui.
async fn connected_with(profile: Settings) -> Session {
    let networks = vec![
        network(HOME, "psk", -4000).connected(),
        network("cafe", "psk", -4000).known(),
    ];
    let mut session = Session::with_networks(Setup::default(), Script::default(), networks).await;
    session.dns.keep_before_start(HOME, profile.profile());
    session.restart();
    session
}

fn press(app: &mut App, code: KeyCode) {
    let effect = handle_terminal_event(app, Event::Key(KeyEvent::from(code)));
    assert_eq!(effect, None);
}

/// Opens the editor for a row.
fn open_editor(app: &mut App, name: &str) {
    while app.begin_config_edit().expect("a row").display_name() != name {
        press(app, KeyCode::Esc);
        press(app, KeyCode::Down);
    }
}

/// What the editor shows. Closes it again.
fn editor(app: &mut App, name: &str) -> WifiConfig {
    open_editor(app, name);
    let config = app.edit_config().clone();
    press(app, KeyCode::Esc);
    config
}

fn shown(session: &mut Session, name: &str) -> Profile {
    let config = editor(&mut session.netui.app, name);
    config.profile().expect("a profile")
}

fn run(session: &Session) -> PathBuf {
    session.private.location().1.join("run")
}

fn notes(session: &Session) -> Vec<String> {
    let logs = session.netui.app.logs();
    logs.filter(|entry| entry.starts_with("Profile of"))
        .map(Into::into)
        .collect()
}

async fn answer(session: &mut Session, key: KeyCode) {
    session.press(key);
    session.until_settled().await;
}

// ---------------------------------------------------------------------------
// What is shown, and what is only checked
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_editor_shows_what_was_kept_before() {
    let mut session = home_with(EVERYTHING).await;

    let config = editor(&mut session.netui.app, HOME);

    assert_eq!(config.ipv4_method, Ipv4Method::Static);
    assert_eq!(config.ip_address, "192.0.2.10/24");
    assert_eq!(config.gateway, "192.0.2.1");
    assert_eq!(config.dns_servers, "9.9.9.9");
    assert_eq!(config.dns_over_tls, DnsOverTlsMode::Strict);
    // The other networks have none.
    assert_eq!(
        editor(&mut session.netui.app, "cafe"),
        WifiConfig::default()
    );

    open_editor(&mut session.netui.app, HOME);
    let screen = session.screen(100, 24);
    assert!(screen.contains("192.0.2.10/24"), "{screen}");
    assert!(screen.contains("Strict"), "{screen}");
}

#[tokio::test]
async fn a_profile_with_a_list_of_servers_is_shown_whole() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    let servers = Settings {
        dns_servers: "9.9.9.9, 149.112.112.112,1.1.1.1",
        ..DEFAULTS
    };
    session.dns.keep_before_start(HOME, servers.profile());
    session.restart();

    let config = editor(&mut session.netui.app, HOME);

    assert_eq!(config.ipv4_method, Ipv4Method::Dhcp);
    assert_eq!(config.profile().unwrap(), servers.profile());
    assert_eq!(config.dns_servers, "9.9.9.9, 149.112.112.112, 1.1.1.1");
}

#[test]
fn every_profile_is_shown_as_what_it_is_or_not_at_all() {
    let other_prefix = Settings {
        address: Some(("198.51.100.77/25", "198.51.100.1")),
        dns_servers: "9.9.9.9,149.112.112.112",
        dns_over_tls: DnsOverTlsMode::Off,
    };
    for settings in [DEFAULTS, STRICT, OFF, SERVERS, EVERYTHING, other_prefix] {
        let profile = settings.profile();
        let config = WifiConfig::showing(&profile).expect("a profile that can be shown");
        assert_eq!(config.profile().unwrap(), profile);
    }
    let config = WifiConfig::showing(&other_prefix.profile()).unwrap();
    assert_eq!(config.ip_address, "198.51.100.77/25");
    assert_eq!(config.gateway, "198.51.100.1");
    assert_eq!(config.dns_servers, "9.9.9.9, 149.112.112.112");
}

#[tokio::test]
async fn ethernet_is_only_checked_if_it_is_saved_again() {
    let mut session = ethernet_with(EVERYTHING).await;
    assert_eq!(shown(&mut session, "eth0"), EVERYTHING.profile());

    session.save("eth0", EVERYTHING);
    session.until_action_ends().await;

    assert_eq!(session.status(), (ETHERNET_IN_USE, false));
    assert!(session.helper().calls().is_empty());
    assert_eq!(session.profile_of(""), Some(EVERYTHING.profile()));
}

#[tokio::test]
async fn ethernet_is_tried_and_asked_about_if_it_is_changed() {
    let mut session = ethernet_with(EVERYTHING).await;

    session.save("eth0", SERVERS);
    let question = session.until_asked().await;

    assert_eq!(question.settings, "DNS 9.9.9.9");
    assert_eq!(session.helper().calls(), ["Apply eth0"]);
    session.press(KeyCode::Char('n'));
    session.until_action_ends().await;

    // The one that was kept is back, and is what the editor shows.
    assert_eq!(session.profile_of(""), Some(EVERYTHING.profile()));
    assert_eq!(shown(&mut session, "eth0"), EVERYTHING.profile());
}

#[tokio::test]
async fn ethernet_with_all_defaults_removes_the_profile_after_asking() {
    let mut session = ethernet_with(EVERYTHING).await;

    session.save("eth0", DEFAULTS);
    let question = session.until_asked().await;
    assert_eq!(question.settings, "the default settings");
    answer(&mut session, KeyCode::Char('y')).await;

    let removed = format!("Ethernet eth0, profile removed, {OWN_FILE} applies on eth0");
    assert_eq!(session.status(), (removed.as_str(), false));
    assert_eq!(
        session.helper().calls(),
        ["Apply eth0", "Keep", "Remove eth0"]
    );
    assert_eq!(session.profile_of(""), None);
    assert_eq!(shown(&mut session, "eth0"), Profile::default());
}

#[tokio::test]
async fn the_connected_network_is_only_checked_if_it_is_saved_again() {
    let mut session = connected_with(EVERYTHING).await;
    assert_eq!(shown(&mut session, HOME), EVERYTHING.profile());

    session.save(HOME, EVERYTHING);
    session.until_action_ends().await;

    assert_eq!(session.status(), (CONNECTED_IN_USE, false));
    assert!(session.helper().calls().is_empty());
}

#[tokio::test]
async fn the_connected_network_is_tried_and_asked_about_if_it_is_changed() {
    let mut session = connected_with(EVERYTHING).await;

    session.save(HOME, SERVERS);
    let question = session.until_asked().await;

    assert_eq!(question.settings, "DNS 9.9.9.9");
    session.press(KeyCode::Char('n'));
    session.until_action_ends().await;
    assert_eq!(session.profile_of(HOME), Some(EVERYTHING.profile()));
    assert_eq!(shown(&mut session, HOME), EVERYTHING.profile());

    // And kept.
    session.save(HOME, SERVERS);
    session.until_asked().await;
    answer(&mut session, KeyCode::Char('y')).await;
    assert_eq!(session.profile_of(HOME), Some(SERVERS.profile()));
    assert_eq!(shown(&mut session, HOME), SERVERS.profile());
}

#[tokio::test]
async fn the_connected_network_with_all_defaults_removes_the_profile_after_asking() {
    let mut session = connected_with(EVERYTHING).await;

    session.save(HOME, DEFAULTS);
    session.until_asked().await;
    answer(&mut session, KeyCode::Char('y')).await;

    let removed = format!("Wi-Fi home, profile removed, {OWN_FILE} applies on wlan3");
    assert_eq!(session.status(), (removed.as_str(), false));
    assert_eq!(session.profile_of(HOME), None);
    assert_eq!(shown(&mut session, HOME), Profile::default());
}

#[tokio::test]
async fn a_network_that_is_not_connected_is_only_checked_when_it_is_joined() {
    let mut session = home_with(EVERYTHING).await;

    session.connect(HOME).await;

    assert_eq!(session.status(), (JOINED_IN_USE, false));
    assert!(session.helper().calls().is_empty());
    assert_eq!(session.profile_of(HOME), Some(EVERYTHING.profile()));
}

#[tokio::test]
async fn a_network_that_is_not_connected_is_tried_and_asked_about_if_it_is_changed() {
    let mut session = home_with(EVERYTHING).await;
    session.save(HOME, SERVERS);
    assert_eq!(
        session.netui.app.status_message(),
        "Profile saved, not in use until you connect again"
    );

    let question = session.connect_until_asked(HOME).await;

    assert_eq!(question.settings, "DNS 9.9.9.9");
    session.press(KeyCode::Char('n'));
    session.until_action_ends().await;
    assert_eq!(session.profile_of(HOME), Some(EVERYTHING.profile()));
}

#[tokio::test]
async fn a_network_that_is_not_connected_with_all_defaults_removes_the_profile_after_asking() {
    let mut session = home_with(EVERYTHING).await;
    session.save(HOME, DEFAULTS);

    let question = session.connect_until_asked(HOME).await;
    assert_eq!(question.settings, "the default settings");
    answer(&mut session, KeyCode::Char('y')).await;

    let removed = format!("Connected to home, profile removed, {OWN_FILE} applies on wlan3");
    assert_eq!(session.status(), (removed.as_str(), false));
    assert_eq!(
        session.helper().calls().last().unwrap(),
        "Remove wlan3 home"
    );
    assert_eq!(session.profile_of(HOME), None);
    assert_eq!(shown(&mut session, HOME), Profile::default());
}

/// What the profile of the network that was found says counts, and not netui's own choice.
#[tokio::test]
async fn a_profile_that_was_found_replaces_the_choice_for_eduroam() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    assert_eq!(shown(&mut session, "eduroam"), OFF.profile());

    session.dns.keep_before_start("eduroam", SERVERS.profile());
    session.restart();

    assert_eq!(shown(&mut session, "eduroam"), SERVERS.profile());
    session.connect("eduroam").await;
    let status = session.status().0;
    assert_eq!(status, "Connected to eduroam, DNS 9.9.9.9 in use on wlan3");
    assert!(session.helper().calls().is_empty());
}

#[tokio::test]
async fn a_forgotten_network_loses_the_profile_that_was_found() {
    let mut session = home_with(EVERYTHING).await;

    session.forget(HOME).await;

    assert_eq!(
        session.status(),
        ("Network home forgotten, profile removed", false)
    );
    assert_eq!(session.helper().calls(), ["Remove wlan3 home"]);
    assert_eq!(session.profile_of(HOME), None);
    assert_eq!(shown(&mut session, HOME), Profile::default());
}

// ---------------------------------------------------------------------------
// What is left out
// ---------------------------------------------------------------------------

/// What `home` has on disk: the file and the version in use.
fn files_of_home(session: &Session) -> (PathBuf, PathBuf) {
    let name = file_on("wlan3", HOME);
    (
        run(session).join(&name),
        run(session).join(format!("{name}.d")),
    )
}

/// Starts again with the profile of `home` changed by `spoil`. It is not counted, for one line in
/// the log.
async fn spoiled(spoil: impl FnOnce(&Session), reason: &str) -> Session {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start(HOME, EVERYTHING.profile());
    // One that is all right.
    session.dns.keep_before_start("cafe", SERVERS.profile());
    spoil(&session);

    session.restart();

    assert_eq!(shown(&mut session, HOME), Profile::default());
    assert_eq!(shown(&mut session, "cafe"), SERVERS.profile());
    let line = format!("Profile of home on wlan3 not counted: {reason}");
    assert_eq!(
        notes(&session),
        [line],
        "{:?}",
        session.netui.app.logs().collect::<Vec<_>>()
    );
    session
}

#[tokio::test]
async fn a_change_that_is_not_kept_is_not_counted() {
    let reason = "its last change has not been kept";
    let session = spoiled(|session| session.dns.leave_on_trial(HOME), reason).await;

    // Nothing is known about it, so netui does not claim to.
    let wanted = wanted(&session);
    assert!(wanted.kept.is_none() && !wanted.is_chosen);
}

#[tokio::test]
async fn a_link_that_leads_elsewhere_is_not_counted() {
    let reason = "its link leads somewhere else";
    spoiled(
        |session| {
            let (file, _) = files_of_home(session);
            fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink("/etc/systemd/network/20-wifi.network", &file).unwrap();
        },
        reason,
    )
    .await;
    spoiled(
        |session| {
            let (file, directory) = files_of_home(session);
            fs::remove_file(&file).unwrap();
            fs::write(
                &file,
                fs::read_to_string(directory.join("99-netui.conf")).unwrap(),
            )
            .unwrap();
        },
        reason,
    )
    .await;
}

#[tokio::test]
async fn a_profile_whose_files_are_gone_is_not_counted() {
    spoiled(
        |session| fs::remove_dir_all(files_of_home(session).1).unwrap(),
        "its files are gone",
    )
    .await;
    spoiled(
        |session| fs::remove_file(files_of_home(session).1.join("99-netui.conf")).unwrap(),
        "its files are gone",
    )
    .await;
}

#[tokio::test]
async fn text_that_netui_did_not_write_is_not_counted() {
    let own = |session: &Session| files_of_home(session).1.join("99-netui.conf");
    let written = |session: &Session| fs::read_to_string(own(session)).unwrap();
    let reason = "its text is not what netui writes";

    spoiled(|session| fs::write(own(session), "").unwrap(), reason).await;
    spoiled(
        |session| fs::write(own(session), [0xff, 0xfe, b'\n']).unwrap(),
        reason,
    )
    .await;
    spoiled(
        |session| fs::write(own(session), written(session) + "[Link]\nMTUBytes=9000\n").unwrap(),
        reason,
    )
    .await;
    spoiled(
        |session| {
            fs::write(
                own(session),
                written(session).replace("[Route]", "[Route]\nTable=1"),
            )
            .unwrap()
        },
        reason,
    )
    .await;
}

#[tokio::test]
async fn the_text_of_another_link_is_not_counted() {
    let other = file::write(
        &link_on("wlan3", "cafe"),
        &EVERYTHING.profile(),
        Base {
            dhcp: Dhcp::Yes,
            route_metric: None,
        },
    );
    let reason = "its text is for another link than its name";
    spoiled(
        |session| fs::write(files_of_home(session).1.join("99-netui.conf"), other).unwrap(),
        reason,
    )
    .await;
}

#[tokio::test]
async fn text_that_is_too_large_is_not_counted() {
    spoiled(
        |session| {
            let path = files_of_home(session).1.join("99-netui.conf");
            let text = fs::read_to_string(&path).unwrap();
            fs::write(path, text + &"#".repeat(1 << 20)).unwrap();
        },
        "its text is too large",
    )
    .await;
}

#[tokio::test]
async fn text_that_is_not_a_plain_file_is_not_counted() {
    let path = |session: &Session| files_of_home(session).1.join("99-netui.conf");
    spoiled(
        |session| {
            let path = path(session);
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("/etc/passwd", path).unwrap();
        },
        "its text is a link",
    )
    .await;
    // Reading it would not end.
    spoiled(
        |session| {
            let path = path(session);
            fs::remove_file(&path).unwrap();
            assert!(
                Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
        },
        "its text is not a regular file",
    )
    .await;
    spoiled(
        |session| {
            let path = path(session);
            fs::remove_file(&path).unwrap();
            fs::create_dir(path).unwrap();
        },
        "its text is not a regular file",
    )
    .await;
}

#[tokio::test]
async fn a_file_that_cannot_be_read_is_not_counted() {
    let path = |session: &Session| files_of_home(session).1.join("99-netui.conf");
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start(HOME, EVERYTHING.profile());
    fs::set_permissions(path(&session), fs::Permissions::from_mode(0o000)).unwrap();
    // root can read anything.
    if fs::read(path(&session)).is_ok() {
        return;
    }

    session.restart();

    assert_eq!(shown(&mut session, HOME), Profile::default());
    let notes = notes(&session);
    assert_eq!(notes.len(), 1, "{notes:?}");
    let start = "Profile of home on wlan3 not counted: cannot open its text: Permission denied";
    assert!(notes[0].starts_with(start), "{notes:?}");
}

#[tokio::test]
async fn a_directory_that_cannot_be_read_gives_one_line_and_no_profile() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start(HOME, EVERYTHING.profile());
    let directory = run(&session);
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o000)).unwrap();
    let is_root = fs::read_dir(&directory).is_ok();

    session.restart();

    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    if is_root {
        return;
    }
    assert_eq!(shown(&mut session, HOME), Profile::default());
    let logs: Vec<_> = session.netui.app.logs().collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(
        logs[0].starts_with("Cannot look for kept profiles: Permission denied"),
        "{logs:?}"
    );
}

#[tokio::test]
async fn no_directory_is_no_profile_and_not_an_error() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    assert!(!run(&session).exists());

    session.restart();

    assert_eq!(shown(&mut session, HOME), Profile::default());
    assert_eq!(session.netui.app.logs().count(), 0);
}

#[tokio::test]
async fn other_names_are_skipped_without_a_word() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start(HOME, EVERYTHING.profile());
    let name = file_on("wlan3", HOME);
    let directory = run(&session);
    let lower = "00-netui-wifi-686f6d65-wlan3.network";
    assert_eq!(name, lower);
    for other in [
        "README",
        "20-wifi.network",
        "00-netui-wifi-686F6D65-wlan3.network",
        "00-netui-wifi-xyz-wlan3.network",
        "00-netui-wifi-686f6d65-.network",
        "00-netui-ether-.network",
        "00-netui-wifi-686f6d65-wlan4.network.d.swap",
        "00-netui-wifi-686f6d65-wlan9.network.d",
    ] {
        fs::write(directory.join(other), "[Match]\nName=wlan3\n").ok();
    }
    fs::create_dir_all(directory.join("00-netui-ether-eth7.network.d")).unwrap();
    let mut odd = b"00-netui-wifi-686f6d65-wlan4.netw".to_vec();
    odd.extend([0xff, 0xfe]);
    fs::write(directory.join(OsString::from_vec(odd)), "").unwrap();

    session.restart();

    // The one that is all right is read, and the rest says nothing.
    assert_eq!(shown(&mut session, HOME), EVERYTHING.profile());
    assert_eq!(session.netui.app.logs().count(), 0);
}

#[tokio::test]
async fn a_name_that_is_drawn_like_another_is_logged_without_the_characters() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    let name = "ho\u{200b}me";
    session.dns.keep_before_start(name, EVERYTHING.profile());
    let text = run(&session).join(format!("{}.d/99-netui.conf", file_on("wlan3", name)));
    fs::write(text, "broken").unwrap();

    session.restart();

    let notes = notes(&session);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(!notes[0].contains('\u{200b}'), "{notes:?}");
    assert!(
        notes[0].starts_with("Profile of ho\u{fffd}me on wlan3 not counted"),
        "{notes:?}"
    );
}

// ---------------------------------------------------------------------------
// A link that networkd does not manage, or an interface that is not there
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_profile_that_networkd_does_not_use_is_not_said_to_be_in_use() {
    for setup in [
        Setup {
            managed: false,
            ..Setup::default()
        },
        Setup {
            networkd_runs: false,
            managed: false,
            ..Setup::default()
        },
        Setup {
            earlier_file: Some("/etc/systemd/network/00-lan.network"),
            ..Setup::default()
        },
    ] {
        let mut session = Session::start(setup, Script::default()).await;
        session.dns.keep_before_start(HOME, EVERYTHING.profile());
        session.restart();
        assert_eq!(shown(&mut session, HOME), EVERYTHING.profile());

        session.start_connection(HOME);
        session.until_action_ends().await;

        let (status, is_error) = session.status();
        assert!(is_error, "{status}");
        assert!(
            !status.contains("in use on") && !status.contains("kept"),
            "{status}"
        );
        assert!(session.helper().calls().is_empty());
    }
}

/// resolved can do what networkd cannot, but only for the mode.
#[tokio::test]
async fn a_mode_on_a_link_that_networkd_does_not_manage_is_checked_through_resolved() {
    let setup = Setup {
        managed: false,
        ..Setup::default()
    };
    let mut session = Session::start(setup, Script::default()).await;
    session.dns.keep_before_start(HOME, STRICT.profile());
    session.restart();

    session.connect(HOME).await;

    // `until_action_ends` has checked that resolved uses what the status says.
    let (status, is_error) = session.status();
    assert!(!is_error, "{status}");
    assert_eq!(session.dns.mode_in_use(), "yes");
    assert!(session.helper().calls().is_empty());
}

/// For the profiles on `wlan9`, which is not there.
fn write_for_wlan9(session: &Session, profile: &Profile) {
    let link = Link::Wifi {
        interface: netui_helper::InterfaceName::new("wlan9").unwrap(),
        ssid: netui_helper::Ssid::new(HOME.as_bytes()).unwrap(),
    };
    let own = OwnFile {
        path: "/etc/systemd/network/20-wifi.network".into(),
        drop_ins: Vec::new(),
        base: Base {
            dhcp: Dhcp::Yes,
            route_metric: None,
        },
    };
    let mut store = Store::open(&run(session)).expect("a directory that nobody else can write to");
    store.apply(&link, profile, &own).unwrap();
    store.keep(&link).unwrap();
}

#[tokio::test]
async fn a_profile_for_an_interface_that_is_not_there_is_not_used() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    fs::create_dir_all(run(&session)).unwrap();
    write_for_wlan9(&session, &EVERYTHING.profile());
    let name = store::file_name(&link_on("wlan9", HOME));
    assert!(fs::symlink_metadata(run(&session).join(name)).is_ok());
    session.restart();

    // It is nothing for this adapter, and not counted for it.
    assert_eq!(shown(&mut session, HOME), Profile::default());
    session.connect(HOME).await;

    let (status, is_error) = session.status();
    assert!(!is_error, "{status}");
    assert_eq!(
        status,
        "Connected to home without the profile that is only for wlan9"
    );
    assert!(session.helper().calls().is_empty());
    assert_eq!(session.profile_of(HOME), None);
}

// ---------------------------------------------------------------------------
// What the user does wins
// ---------------------------------------------------------------------------

fn home_on_wlan3() -> ConfigTarget {
    ConfigTarget::Wifi {
        interface: "wlan3".into(),
        ssid: HOME.into(),
    }
}

/// netui is started, the user does something, and then the profiles are read: of `home` and
/// `cafe`.
async fn before_the_reading(user_does: impl FnOnce(&mut Session)) -> Session {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start(HOME, EVERYTHING.profile());
    session.dns.keep_before_start("cafe", STRICT.profile());
    session.restart_unread();

    user_does(&mut session);
    session.read_profiles();

    // What nobody has touched is read.
    assert_eq!(shown(&mut session, "cafe"), STRICT.profile());
    session
}

fn wanted(session: &Session) -> crate::model::WantedProfile {
    session.netui.app.wanted_profile(&session.network(HOME))
}

#[tokio::test]
async fn what_the_user_saved_is_not_overwritten() {
    let mut session = before_the_reading(|session| session.save(HOME, SERVERS)).await;

    assert_eq!(shown(&mut session, HOME), SERVERS.profile());
    let wanted = wanted(&session);
    assert!(wanted.kept.is_none() && wanted.is_chosen);
}

#[tokio::test]
async fn what_was_kept_in_this_session_is_not_overwritten() {
    for kept in [Some(SERVERS.profile()), None] {
        let target = home_on_wlan3();
        let expected = kept.clone();
        let mut session = before_the_reading(|session| {
            let event = BackendEvent::ProfileKept {
                target,
                profile: kept,
            };
            session.netui.apply_backend_event(event);
        })
        .await;

        assert_eq!(wanted(&session).kept, expected);
        // The editor is that of the session, which has not seen a profile of its own.
        assert_eq!(shown(&mut session, HOME), Profile::default());
    }
}

#[tokio::test]
async fn what_was_removed_in_this_session_is_not_brought_back() {
    let target = home_on_wlan3();
    let mut session = before_the_reading(|session| {
        session
            .netui
            .apply_backend_event(BackendEvent::ProfileRemoved { target });
    })
    .await;

    assert_eq!(wanted(&session).kept, None);
    assert_eq!(shown(&mut session, HOME), Profile::default());
}

#[tokio::test]
async fn what_is_not_confirmed_in_this_session_is_not_overwritten() {
    let target = home_on_wlan3();
    let mut session = before_the_reading(|session| {
        session
            .netui
            .apply_backend_event(BackendEvent::ProfileUnconfirmed { target });
    })
    .await;

    assert_eq!(wanted(&session).kept, None);
    assert_eq!(shown(&mut session, HOME), Profile::default());
}

#[tokio::test]
async fn a_network_that_was_forgotten_is_not_brought_back() {
    for interface in [None, Some("wlan3".to_owned())] {
        let mut session = before_the_reading(|session| {
            let event = BackendEvent::NetworkForgotten {
                ssid: HOME.into(),
                interface,
                uncertain: Vec::new(),
            };
            session.netui.apply_backend_event(event);
        })
        .await;

        assert_eq!(wanted(&session).kept, None);
        assert_eq!(shown(&mut session, HOME), Profile::default());
    }

    // Another adapter's is not this one's.
    let mut session = before_the_reading(|session| {
        let event = BackendEvent::NetworkForgotten {
            ssid: HOME.into(),
            interface: Some("wlan4".into()),
            uncertain: Vec::new(),
        };
        session.netui.apply_backend_event(event);
    })
    .await;
    assert_eq!(shown(&mut session, HOME), EVERYTHING.profile());
}

#[tokio::test]
async fn a_second_reading_is_ignored() {
    let mut session = home_with(EVERYTHING).await;
    session.save(HOME, SERVERS);

    session.read_profiles();

    assert_eq!(shown(&mut session, HOME), SERVERS.profile());
}

// ---------------------------------------------------------------------------
// At startup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_backends_read_the_profiles_in_the_background() {
    let session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start(HOME, EVERYTHING.profile());
    let bus = session.netui.actions.bus.clone();
    let mut netui = Netui::new(bus.clone());
    list_networks(&mut netui.app, listed(&bus).await);

    netui.start_backends();
    // The services have events of their own, and they do not stop.
    let reading = async {
        loop {
            let event = netui.recv_backend_event().await.expect("an event");
            let is_read = matches!(event, BackendEvent::ProfilesRead { .. });
            netui.apply_backend_event(event);
            if is_read {
                break;
            }
        }
    };
    let found = tokio::time::timeout(std::time::Duration::from_secs(5), reading).await;

    assert!(found.is_ok(), "no profiles were read");
    assert_eq!(
        editor(&mut netui.app, HOME).profile().unwrap(),
        EVERYTHING.profile()
    );
}

// ---------------------------------------------------------------------------
// What is not certain counts as unknown
// ---------------------------------------------------------------------------

/// What a failed removal leaves: the user has kept the defaults, and the file is still there.
/// It is not taken, so that joining is what it was before: no call, no password, no question.
#[tokio::test]
async fn a_profile_with_all_defaults_is_not_taken() {
    let mut session = home_with(DEFAULTS).await;
    let wanted = wanted(&session);
    assert!(!wanted.is_chosen && !wanted.may_replace && wanted.kept.is_none());
    assert_eq!(session.netui.app.logs().count(), 0);

    session.connect(HOME).await;

    assert_eq!(session.status(), ("Connected to home", false));
    assert!(session.helper().calls().is_empty());
}

/// Saving the defaults still finds the file and removes it, after asking.
#[tokio::test]
async fn saved_defaults_remove_a_profile_with_all_defaults() {
    let mut session = home_with(DEFAULTS).await;
    session.save(HOME, DEFAULTS);

    let question = session.connect_until_asked(HOME).await;
    assert_eq!(question.settings, "the default settings");
    answer(&mut session, KeyCode::Char('y')).await;

    let removed = format!("Connected to home, profile removed, {OWN_FILE} applies on wlan3");
    assert_eq!(session.status(), (removed.as_str(), false));
    assert_eq!(session.profile_of(HOME), None);
}

/// netui's own choice stays, since nothing was taken.
#[tokio::test]
async fn a_profile_with_all_defaults_does_not_replace_the_choice_for_eduroam() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.dns.keep_before_start("eduroam", DEFAULTS.profile());
    session.restart();

    assert_eq!(shown(&mut session, "eduroam"), OFF.profile());
}

/// On a link that networkd does not manage, resolved sets the mode, and netui writes down that
/// it did. That is no reason to leave the profile out the next time, or the mode would be set
/// and reset in turns.
#[tokio::test]
async fn a_mode_that_the_profile_has_is_set_again_after_every_restart() {
    let mut session = Session::start(super::unkept::unmanaged(), Script::default()).await;
    session.dns.keep_before_start(HOME, STRICT.profile());
    for _ in 0..3 {
        session.restart();
        assert_eq!(shown(&mut session, HOME), STRICT.profile());

        session.connect(HOME).await;

        assert_eq!(session.dns.mode_in_use(), "yes", "{:?}", session.status());
        assert!(!session.private.read("markers/kept-dot-wlan3").is_empty());
        assert_eq!(notes(&session), [""; 0]);
    }
}

/// A file for networkd outranks the mode in resolved, which was kept later.
#[tokio::test]
async fn a_profile_is_not_counted_if_another_mode_was_kept_for_the_same_network() {
    // The mode that was kept, and the profile on disk. The mode in the profile is not the one that
    // was kept, or the profile has more than a mode.
    for (kept, on_disk) in [(OFF, EVERYTHING), (OFF, STRICT), (STRICT, EVERYTHING)] {
        let unmanaged = super::unkept::unmanaged();
        let mut session = Session::with_home(unmanaged, Script::default(), kept).await;
        session.connect_and_keep(HOME).await;
        assert!(!session.private.read("markers/kept-dot-wlan3").is_empty());
        session.dns.keep_before_start(HOME, on_disk.profile());

        session.restart();

        let line = "Profile of home on wlan3 not counted: a mode that netui kept through \
                    resolved may outrank it";
        assert_eq!(notes(&session), [line]);
        assert_eq!(shown(&mut session, HOME), Profile::default());
        let wanted = wanted(&session);
        assert!(wanted.kept.is_none() && !wanted.is_chosen);
    }
}

#[tokio::test]
async fn a_profile_is_not_counted_while_an_older_version_is_left() {
    spoiled(
        |session| session.dns.leave_swap(HOME),
        "an older version is left, so networkd may use another one",
    )
    .await;
}

/// The profile cannot be counted, but is there. Saving defaults has to find it.
#[tokio::test]
async fn saved_defaults_remove_a_profile_that_was_not_counted() {
    type Spoil = fn(&Session);
    let spoils: [Spoil; 3] = [
        |session| session.dns.leave_on_trial(HOME),
        |session| session.dns.leave_swap(HOME),
        |session| {
            let text = files_of_home(session).1.join("99-netui.conf");
            fs::write(text, "broken").unwrap();
        },
    ];
    for spoil in spoils {
        let mut session = Session::start(Setup::default(), Script::default()).await;
        session.dns.keep_before_start(HOME, EVERYTHING.profile());
        spoil(&session);
        session.restart();
        session.save(HOME, DEFAULTS);

        let question = session.connect_until_asked(HOME).await;
        assert_eq!(question.settings, "the default settings");
        answer(&mut session, KeyCode::Char('y')).await;

        let removed = format!("Connected to home, profile removed, {OWN_FILE} applies on wlan3");
        assert_eq!(session.status(), (removed.as_str(), false));
        assert_eq!(session.profile_of(HOME), None);
    }
}

/// Only what an action has brought about counts: a change that is undone or refused leaves the
/// profile that was found.
#[tokio::test]
async fn profiles_that_are_read_during_an_action_wait_for_its_outcome() {
    for (key, expected) in [
        (KeyCode::Char('n'), EVERYTHING),
        (KeyCode::Esc, EVERYTHING),
        (KeyCode::Char('y'), SERVERS),
    ] {
        let mut session = Session::with_ethernet(Setup::default(), Script::default()).await;
        session.dns.keep_before_start("", EVERYTHING.profile());
        session.restart_unread();
        session.save("eth0", SERVERS);
        session.until_asked().await;

        session.read_profiles();
        session.press(key);
        session.until_action_ends().await;
        session.until_read_again().await;

        assert_eq!(shown(&mut session, "eth0"), expected.profile());
        assert_eq!(session.profile_of(""), Some(expected.profile()));
        // And it is known to be kept: the same values are only checked.
        let calls = session.helper().calls().len();
        session.save("eth0", expected);
        session.until_action_ends().await;
        assert_eq!(session.helper().calls().len(), calls);
    }
}

#[tokio::test]
async fn a_profile_that_is_read_during_an_action_is_taken_when_it_ends() {
    let mut session = Session::with_ethernet(Setup::default(), Script::default()).await;
    session.dns.keep_before_start("", EVERYTHING.profile());
    session.restart_unread();
    session.save("eth0", EVERYTHING);
    // Not asked: only checked, and that takes a moment.
    session.read_profiles();
    session.until_action_ends().await;
    session.until_read_again().await;

    assert_eq!(shown(&mut session, "eth0"), EVERYTHING.profile());
}
