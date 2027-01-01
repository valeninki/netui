//! Forgetting a network takes what netui has kept for it out of use as well: first the Wi-Fi
//! service, then the profiles and the DNS-over-TLS modes. Everything runs on a private bus.

use std::{
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    time::Duration,
};

use crossterm::event::KeyCode;
use netui_helper::Profile;

use super::{
    list_networks,
    mock_bus::{
        PrivateBus,
        dns::{MockDns, Polkit, Setup, file_on},
        helper::{MockHelper, Reply, Script},
        iwd::{known_path, network, network_path, station},
        wpa_supplicant::{Bss, MockWpaSupplicant},
    },
    session::{DEFAULTS, EVERYTHING, STRICT, Session, TIMEOUTS, listed, soon},
    unkept::{GLOBAL, OFF, someone_sets, unmanaged},
};
use crate::{
    Netui,
    event::{BackendEvent, Effect},
};

const REMOVED: (&str, bool) = ("Network home forgotten, profile removed", false);
const NOTHING_KEPT: (&str, bool) = ("Network home forgotten", false);
const RESET: (&str, bool) = (
    "Network home forgotten, DoT reset to default on wlan3",
    false,
);
const REMOVE: &str = "Remove wlan3 home";
const KEPT_MODE: &str = "markers/kept-dot-wlan3";

/// The profile of `home` is kept and in use.
async fn with_profile() -> Session {
    let mut session = Session::with_home(Setup::default(), Script::default(), EVERYTHING).await;
    session.connect_and_keep("home").await;
    session
}

/// DoT off is kept for `home`, on a link that networkd does not manage.
async fn with_mode() -> Session {
    let mut session = Session::with_home(unmanaged(), Script::default(), OFF).await;
    session.connect_and_keep("home").await;
    assert_eq!(session.dns.mode_in_use(), "no");
    session
}

/// What the editor shows for `home`. Closes it again.
fn shown(session: &mut Session) -> Profile {
    while session
        .netui
        .app
        .begin_config_edit()
        .expect("a row")
        .display_name()
        != "home"
    {
        session.press(KeyCode::Esc);
        session.press(KeyCode::Down);
    }
    let profile = session
        .netui
        .app
        .edit_config()
        .profile()
        .expect("a profile");
    session.press(KeyCode::Esc);
    profile
}

/// iwd needs the passphrase then.
fn join_again(session: &mut Session) {
    let home = session.network("home");
    let password = Some("correct horse".into());
    let effect = session.netui.app.connect(home, password);
    session.netui.run(effect);
}

fn removals(session: &Session) -> usize {
    let calls = session.helper().calls();
    calls.iter().filter(|call| call.contains("Remove")).count()
}

fn has_logged(session: &Session, text: &str) -> bool {
    session.netui.app.logs().any(|entry| entry == text)
}

/// The name of the profile of `home` on `wlan4`, for [`PrivateBus::write`].
fn file_on_wlan4() -> String {
    format!("run/{}", file_on("wlan4", "home"))
}

fn is_there(session: &Session, name: &str) -> bool {
    session.private.location().1.join(name).exists()
}

/// Another adapter sees `home`, and this one does not any more. So the row of `home` is that of
/// `wlan4`, and what is kept for it is on `wlan3`.
async fn moves_to_wlan4(session: &mut Session) {
    let home = network("home", "psk", -4000).known();
    session.iwd.lose(&network_path(3, "home", "psk"));
    session.iwd.plug_in(station(4, vec![home])).await;
    session.refresh().await;
    assert_eq!(session.network("home").objects.interface, "wlan4");
}

// ---------------------------------------------------------------------------
// One profile
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forgetting_a_network_removes_its_profile() {
    for (is_restarted, is_connected) in [(false, true), (true, true), (false, false)] {
        let mut session = with_profile().await;
        if !is_connected {
            session.disconnect("home").await;
        }
        if is_restarted {
            session.restart();
        }

        session.forget("home").await;

        assert_eq!(session.status(), REMOVED);
        assert_eq!(session.last_log(), REMOVED.0);
        assert!(!session.iwd.is_saved("home", "psk"));
        assert_eq!(session.profile_of("home"), None);
        assert_eq!(session.helper().calls().last().unwrap(), REMOVE);
        assert_eq!(shown(&mut session), Profile::default());

        // netui does not think that it is still kept.
        session.save("home", EVERYTHING);
        join_again(&mut session);
        session.until_asked().await;
    }
}

#[tokio::test]
async fn d_and_y_do_the_same() {
    let mut session = with_profile().await;
    shown(&mut session);

    session.press(KeyCode::Char('d'));
    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;

    assert_eq!(session.status(), REMOVED);
    assert_eq!(session.profile_of("home"), None);
}

/// Nobody should have to type a password for nothing, or install the helper.
#[tokio::test]
async fn forgetting_a_network_without_a_profile_does_not_need_the_helper() {
    let mut session = Session::start(Setup::default(), Script::default()).await;
    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    assert_eq!(session.helper().calls(), [""; 0]);
    assert_eq!(session.dns.calls(), [""; 0]);

    // Saved for the next connection, which does not come.
    let mut session = Session::with_home(Setup::default(), None, STRICT).await;
    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    assert_eq!(shown(&mut session), Profile::default());
}

#[tokio::test]
async fn the_profile_of_another_network_stays() {
    let mut session = with_profile().await;

    session.forget("cafe").await;

    assert_eq!(session.status(), ("Network cafe forgotten", false));
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    assert_eq!(shown(&mut session), EVERYTHING.profile());
    assert_eq!(removals(&session), 0);
}

/// Without it, the network would still be there and be joined with other settings.
#[tokio::test]
async fn the_profile_stays_if_the_network_is_not_forgotten() {
    let mut session = with_profile().await;
    session.iwd.fail("Forget", "Operation failed");
    session.forget("home").await;
    let failed = "Error: backend operation failed: net.connman.iwd.Failed: Operation failed";
    assert_eq!(session.status(), (failed, true));
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    assert_eq!(removals(&session), 0);
    assert_eq!(shown(&mut session), EVERYTHING.profile());

    for has_profile in [true, false] {
        let mut session = if has_profile {
            with_profile().await
        } else {
            Session::start(Setup::default(), Script::default()).await
        };
        session.iwd.silence("Forget");
        session.start_forgetting("home");
        let forget = format!("Forget {}", known_path("home", "psk"));
        session.iwd.received(&forget).await;
        session.press(KeyCode::Esc);
        session.until_action_ends().await;

        let stopped = "Stopped waiting, home may still be forgotten";
        let status = if has_profile {
            format!("{stopped}. Its profile stays")
        } else {
            stopped.into()
        };
        assert_eq!(session.status(), (status.as_str(), false));
        assert_eq!(session.profile_of("home").is_some(), has_profile);
        assert_eq!(removals(&session), 0);
    }
}

#[tokio::test]
async fn the_profile_stays_for_another_saved_network_of_that_name() {
    for is_in_range in [true, false] {
        for setup in [Setup::default(), unmanaged()] {
            let networks = vec![
                network("home", "psk", -4000).known(),
                network("home", "8021x", -9000).known(),
            ];
            let mut session = Session::with_networks(setup, Script::default(), networks).await;
            session.save("home", OFF);
            session.connect_and_keep("home").await;
            if !is_in_range {
                session.iwd.lose(&network_path(3, "home", "8021x"));
            }
            let calls = session.dns.calls();

            session.forget("home").await;

            let stays = "Network home forgotten. Its profile stays for another saved network of \
                         that name";
            assert_eq!(session.status(), (stays, false));
            assert!(!session.iwd.is_saved("home", "psk"));
            assert_eq!(session.dns.calls(), calls);
            assert_eq!(removals(&session), 0);
            assert_eq!(shown(&mut session), OFF.profile());
        }
    }

    // There is nothing that could stay.
    let networks = vec![
        network("home", "psk", -4000).known(),
        network("home", "8021x", -9000).known(),
    ];
    let mut session = Session::with_networks(Setup::default(), None, networks).await;
    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
}

/// iwd still lists the network for a moment. That is not another one with its name.
#[tokio::test]
async fn a_network_that_iwd_is_about_to_remove_is_not_another_one() {
    let mut session = with_profile().await;
    session.iwd.delay_removal(Duration::from_secs(1));

    session.forget("home").await;

    assert!(session.iwd.is_saved("home", "psk"));
    assert_eq!(session.status(), REMOVED);
    assert_eq!(session.profile_of("home"), None);
}

#[tokio::test]
async fn the_profile_stays_if_netui_cannot_tell_whether_another_network_has_the_name() {
    let mut session = with_profile().await;
    session.iwd.fail("GetManagedObjects", "Cannot read");

    session.forget("home").await;

    let unknown = "Error: Profile of home still applies on wlan3: cannot tell whether another \
                   saved network has that name: backend operation failed: \
                   net.connman.iwd.Failed: Cannot read. Network forgotten";
    assert_eq!(session.status(), (unknown, true));
    assert_eq!(removals(&session), 0);
    assert_eq!(shown(&mut session), EVERYTHING.profile());

    let mut session = with_profile().await;
    session.iwd.silence("GetManagedObjects");
    session.start_forgetting("home");
    soon("netui reads the names", || {
        let calls = session.iwd.calls();
        let forgotten = calls.iter().skip_while(|call| !call.starts_with("Forget"));
        forgotten
            .skip(1)
            .any(|call| call.starts_with("GetManagedObjects"))
    })
    .await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    let canceled = "Error: Profile of home still applies on wlan3: canceled. Network forgotten";
    assert_eq!(session.status(), (canceled, true));
    assert_eq!(removals(&session), 0);
}

#[tokio::test]
async fn a_profile_that_is_not_removed_is_an_error() {
    const LEFT: &str = "The profile no longer applies, but some files are left";
    let script = |remove, removes_first| Script {
        remove,
        removes_first,
        ..Script::default()
    };
    let refused = Script {
        polkit: Polkit::Denies,
        ..Script::default()
    };
    let waits = Script {
        polkit: Polkit::Waits,
        ..Script::default()
    };
    let applies = "Profile of home still applies on wlan3: ";
    let unsure = "Not confirmed that the profile of home was removed on wlan3: ";
    let problem = "Problem with removing the profile of home on wlan3: ";
    for (script, begin, reason, is_there) in [
        (
            refused,
            applies,
            "Not authorized: polkit does not allow it",
            true,
        ),
        (
            script(Reply::Fails("No space left"), false),
            applies,
            "No space left",
            true,
        ),
        (
            script(Reply::Crashes, false),
            unsure,
            "netui-helper ended without an answer",
            true,
        ),
        (
            waits,
            unsure,
            "timed out: netui-helper did not answer",
            true,
        ),
        (script(Reply::Fails(LEFT), true), problem, LEFT, false),
        (
            script(Reply::Crashes, true),
            problem,
            "netui-helper ended without an answer",
            false,
        ),
    ] {
        let mut session = with_profile().await;
        session.helper().change(|now| *now = script);

        session.forget("home").await;

        let status = format!("Error: {begin}{reason}. Network forgotten");
        assert_eq!(session.status(), (status.as_str(), true));
        assert_eq!(session.last_log(), status);
        assert_eq!(session.profile_of("home").is_some(), is_there);
        assert!(!session.iwd.is_saved("home", "psk"));
        assert_eq!(shown(&mut session), Profile::default());

        // netui does not claim to know what the network uses now.
        session.helper().change(|now| *now = Script::default());
        join_again(&mut session);
        session.until_settled().await;
        let doubt = "Error: Not confirmed which profile is in use. Connected to home";
        assert_eq!(session.status(), (doubt, true));
        // The way out.
        session.disconnect("home").await;
        session.save("home", DEFAULTS);
        join_again(&mut session);
        session.until_asked().await;
        session.press(KeyCode::Char('y'));
        session.until_action_ends().await;
        assert_eq!(session.profile_of("home"), None);
        assert!(!session.netui.app.status_is_error());
    }
}

#[tokio::test]
async fn escape_ends_the_question_for_the_removal() {
    let mut session = with_profile().await;
    session
        .helper()
        .change(|script| script.polkit = Polkit::Waits);
    session.start_forgetting("home");
    session
        .apply_until(|event| matches!(event, BackendEvent::ActionProgress(_)))
        .await;
    let removing = "Removing the profile of home on wlan3...";
    assert_eq!(session.status(), (removing, false));
    soon("polkit asks", || session.helper().is_asking()).await;

    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    let canceled = "Error: Not confirmed that the profile of home was removed on wlan3: \
                    canceled. Network forgotten";
    assert_eq!(session.status(), (canceled, true));
    soon("no question is left", || !session.helper().is_asking()).await;
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
}

// ---------------------------------------------------------------------------
// Several adapters
// ---------------------------------------------------------------------------

/// iwd saves a network for all of them.
#[tokio::test]
async fn forgetting_removes_the_profiles_on_all_adapters() {
    let mut session = with_profile().await;
    let others = [
        format!("run/{}", file_on("wlan4", "cafe")),
        format!("run/{}.d", file_on("wlan4", "home")),
        "run/00-netui-wifi-686F6D65-wlan4.network".into(),
    ];
    for name in [&file_on_wlan4()].into_iter().chain(&others) {
        session.private.write(name, "");
    }

    session.forget("home").await;

    let removed = "Network home forgotten, profiles removed on wlan3 and wlan4";
    assert_eq!(session.status(), (removed, false));
    assert_eq!(session.profile_of("home"), None);
    assert!(!is_there(&session, &file_on_wlan4()));
    let calls = session.helper().calls();
    assert_eq!(calls[calls.len() - 2..], [REMOVE, "Remove wlan4 home"]);
    for name in others {
        assert!(is_there(&session, &name), "{name}");
    }
}

#[tokio::test]
async fn one_removal_can_fail_while_others_work() {
    for (failing, working) in [("wlan3", "wlan4"), ("wlan4", "wlan3")] {
        let mut session = with_profile().await;
        session.private.write(&file_on_wlan4(), "");
        session.helper().change(|script| {
            script.remove = Reply::Fails("No space left");
            script.remove_only_on = Some(failing);
        });

        session.forget("home").await;

        let error = format!("Profile of home still applies on {failing}: No space left");
        let status = format!("Error: {error}. Network forgotten");
        assert_eq!(session.status(), (status.as_str(), true));
        let entry = format!("[Profile] Profile of home removed on {working}");
        assert!(has_logged(&session, &entry));
        assert_eq!(session.profile_of("home").is_some(), failing == "wlan3");
        assert_eq!(is_there(&session, &file_on_wlan4()), failing == "wlan4");
    }
}

#[tokio::test]
async fn the_status_names_every_adapter_with_a_problem() {
    let mut session = with_profile().await;
    session.private.write(&file_on_wlan4(), "");
    session
        .helper()
        .change(|script| script.polkit = Polkit::Denies);
    session.forget("home").await;
    let refused = "Error: Still applies on wlan3 and wlan4: profile of home. Not authorized: \
                   polkit does not allow it. Network forgotten";
    assert_eq!(session.status(), (refused, true));

    // Not for the same reason. The mode of `home` counts like a profile.
    let mut session = with_mode().await;
    session.private.write(&file_on_wlan4(), "");
    session.dns.set_polkit(Polkit::Denies);
    session
        .helper()
        .change(|script| script.remove = Reply::Crashes);
    session.forget("home").await;
    let status = "Error: Still applies on wlan3, not certain on wlan4: profile of home. Network \
                  forgotten. The log says why";
    assert_eq!(session.status(), (status, true));
    let footer = session.footer(140);
    assert!(
        footer.contains("Still applies on wlan3, not certain on wlan4"),
        "{footer}"
    );
    for entry in [
        "[Profile] Error: Profile of home still applies on wlan3: authorization denied or polkit \
         not running",
        "[Profile] Error: Not confirmed that the profile of home was removed on wlan4: \
         netui-helper ended without an answer",
    ] {
        assert!(has_logged(&session, entry), "{entry}");
    }
}

/// Nobody should be asked for another password then.
#[tokio::test]
async fn nothing_else_is_removed_after_escape() {
    let mut session = with_profile().await;
    session.private.write(&file_on_wlan4(), "");
    session
        .helper()
        .change(|script| script.polkit = Polkit::Waits);
    session.start_forgetting("home");
    soon("polkit asks", || session.helper().is_asking()).await;

    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    let status = "Error: Still applies on wlan4, not certain on wlan3: profile of home. Network \
                  forgotten. The log says why";
    assert_eq!(session.status(), (status, true));
    assert_eq!(removals(&session), 1);
}

/// wpa_supplicant saves a network only for its own adapter.
#[tokio::test]
async fn with_wpa_supplicant_the_other_adapters_keep_their_profiles() {
    for has_namesake in [false, true] {
        let private = PrivateBus::start();
        let home = Bss {
            ssid: b"home",
            signal: -40,
            key_mgmt: &["wpa-psk"],
        };
        let mut saved = vec![("\"home\"", "WPA-PSK")];
        if has_namesake {
            saved.push(("686f6d65", "WPA-EAP"));
        }
        let nothing = || (Vec::new(), Vec::new());
        // The last one is `wlan3`. The same name on another adapter does not matter.
        let elsewhere = (Vec::new(), vec![("\"home\"", "WPA-EAP")]);
        let interfaces = vec![nothing(), nothing(), elsewhere, (vec![home], saved)];
        let _mock = MockWpaSupplicant::start(&private, interfaces).await;
        let dns = MockDns::start(&private, Setup::default(), || None).await;
        let helper = MockHelper::start(&private, Script::default(), &dns).await;
        let mut netui = Netui::new(private.bus(TIMEOUTS));
        for interface in ["wlan3", "wlan4"] {
            private.write(&format!("run/{}", file_on(interface, "home")), "");
        }
        let networks = listed(&netui.actions.bus).await;
        let network = networks[0].clone();
        list_networks(&mut netui.app, networks);

        let effect = netui.app.begin(Effect::Forget { network });
        netui.run(effect);
        while netui.app.is_busy() {
            let event = netui.recv_backend_event().await.expect("an event");
            netui.apply_backend_event(event);
        }

        if has_namesake {
            let stays = "Network home forgotten. Its profile stays for another saved network of \
                         that name";
            assert_eq!(netui.app.status_message(), stays);
            assert_eq!(helper.calls(), [""; 0]);
        } else {
            assert_eq!(netui.app.status_message(), REMOVED.0);
            assert_eq!(helper.calls(), [REMOVE]);
        }
    }
}

// ---------------------------------------------------------------------------
// A DNS-over-TLS mode without networkd
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forgetting_resets_the_mode_that_was_kept_for_the_network() {
    for is_restarted in [false, true] {
        let mut session = with_mode().await;
        if is_restarted {
            session.restart();
        }

        session.forget("home").await;

        assert_eq!(session.status(), RESET);
        assert_eq!(session.last_log(), RESET.0);
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
        assert_eq!(session.private.read(KEPT_MODE), "");
        assert_eq!(removals(&session), 0);
        assert_eq!(shown(&mut session), Profile::default());
        // Nothing is left to reset.
        let calls = session.dns.calls().len();
        session.connect("cafe").await;
        assert_eq!(session.status(), ("Connected to cafe", false));
        assert_eq!(session.dns.calls().len(), calls);
    }
}

#[tokio::test]
async fn a_mode_that_is_not_that_of_the_network_stays() {
    // Of another network.
    let mut session = with_mode().await;
    let calls = session.dns.calls();
    session.forget("cafe").await;
    assert_eq!(session.status(), ("Network cafe forgotten", false));
    assert_eq!(session.dns.calls(), calls);

    // Someone else has set it since.
    let mut session = with_mode().await;
    someone_sets(&session.private, "yes").await;
    let calls = session.dns.calls();
    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    assert_eq!(session.dns.calls(), calls);

    // networkd has taken over the link, and its files have the same mode.
    let mut session = with_mode().await;
    session.dns.change(|setup| {
        setup.managed = true;
        setup.global_mode = "no";
    });
    let calls = session.dns.calls();
    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    assert_eq!(session.dns.calls(), calls);
}

#[tokio::test]
async fn a_mode_that_is_not_reset_is_an_error() {
    let mut session = with_mode().await;
    session.dns.set_polkit(Polkit::Denies);
    session.forget("home").await;
    let refused = "Error: Profile of home still applies on wlan3: authorization denied or \
                   polkit not running. Network forgotten";
    assert_eq!(session.status(), (refused, true));
    assert_eq!(session.dns.mode_in_use(), "no");
    // The next connection tries again.
    session.dns.set_polkit(Polkit::Allows);
    session.connect("cafe").await;
    let reset = "Connected to cafe, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));

    let mut session = with_mode().await;
    session.dns.set_polkit(Polkit::Waits);
    session.start_forgetting("home");
    session
        .apply_until(|event| matches!(event, BackendEvent::ActionProgress(_)))
        .await;
    soon("polkit asks", || session.dns.calls().len() > 1).await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    let canceled = "Error: Not confirmed that the profile of home was removed on wlan3: \
                    canceled. Network forgotten";
    assert_eq!(session.status(), (canceled, true));
    // The question is gone with the connection.
    assert_eq!(session.dns.type_password().await, 0);
    assert_eq!(session.dns.mode_in_use(), "no");
}

#[tokio::test]
async fn the_mode_on_another_adapter_is_reset_as_well() {
    let mut session = with_mode().await;
    moves_to_wlan4(&mut session).await;

    session.forget("home").await;

    assert_eq!(session.status(), RESET);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    // netui knows that this adapter has no mode any more.
    let calls = session.dns.calls().len();
    session.connect("cafe").await;
    assert_eq!(session.status(), ("Connected to cafe", false));
    assert_eq!(session.dns.calls().len(), calls);
}

#[tokio::test]
async fn a_reset_that_is_still_running_on_an_adapter_is_not_disturbed() {
    for is_on_other_adapter in [true, false] {
        let mut session = with_mode().await;
        session.dns.set_polkit(Polkit::Waits);
        session.start_connection("cafe");
        session.until_action_ends().await;
        let pending = "DoT pending. Connected to cafe";
        assert_eq!(session.status(), (pending, false));
        let calls = session.dns.calls().len() + 1;
        soon("polkit asks", || session.dns.calls().len() == calls).await;
        if is_on_other_adapter {
            moves_to_wlan4(&mut session).await;
        }

        session.start_forgetting("home");
        session
            .assert_no_event_for(Duration::from_millis(200))
            .await;
        let is_saved = session.iwd.is_saved("home", "psk");
        assert_eq!(is_saved, !is_on_other_adapter);
        assert_eq!(session.dns.type_password().await, 1);
        session.until_action_ends().await;

        assert_eq!(session.status(), NOTHING_KEPT);
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
        assert_eq!(session.dns.calls().len(), calls);
        assert!(has_logged(
            &session,
            "[DNS] Connected to cafe, DoT reset to default on wlan3"
        ));
    }

    // Nothing has happened yet while netui waits for the adapter.
    let mut session = with_mode().await;
    session.dns.set_polkit(Polkit::Waits);
    session.start_connection("cafe");
    session.until_action_ends().await;
    session.start_forgetting("home");
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    assert_eq!(session.status(), ("Forget canceled", false));
    assert!(session.iwd.is_saved("home", "psk"));
}

/// Without a place to write it down, only this netui knows that it has set the mode.
#[tokio::test]
async fn a_mode_that_is_not_written_down_is_reset_as_well() {
    async fn not_written_down() -> Session {
        let mut session = Session::with_home(unmanaged(), Script::default(), OFF).await;
        session.private.write("markers", "not a directory");
        session.connect_and_keep("home").await;
        assert_eq!(session.dns.mode_in_use(), "no");
        session
    }

    for is_on_other_adapter in [false, true] {
        let mut session = not_written_down().await;
        if is_on_other_adapter {
            moves_to_wlan4(&mut session).await;
        }
        session.forget("home").await;
        assert_eq!(session.status(), RESET);
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
    }

    // Another one was tried since, and undone.
    let mut session = not_written_down().await;
    session.refresh().await;
    session.save("home", STRICT);
    session.until_asked().await;
    session.undo().await;
    assert_eq!(session.dns.mode_in_use(), "no");
    session.forget("home").await;
    assert_eq!(session.status(), RESET);

    let mut session = not_written_down().await;
    session.dns.set_polkit(Polkit::Denies);
    session.forget("home").await;
    let refused = "Error: Profile of home still applies on wlan3: authorization denied or \
                   polkit not running. Network forgotten";
    assert_eq!(session.status(), (refused, true));

    // The mode of another network, or of someone else.
    let mut session = not_written_down().await;
    session.forget("cafe").await;
    assert_eq!(session.status(), ("Network cafe forgotten", false));
    assert_eq!(session.dns.mode_in_use(), "no");
    someone_sets(&session.private, "yes").await;
    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    assert_eq!(session.dns.mode_in_use(), "yes");
}

/// Neither a mode that was refused nor a reset that was makes it that of another network.
#[tokio::test]
async fn netui_remembers_whose_mode_the_adapter_still_has() {
    for (settings, polkit) in [
        (None, Polkit::Denies),
        (None, Polkit::Waits),
        (Some(STRICT), Polkit::Denies),
    ] {
        let mut session = Session::with_home(unmanaged(), Script::default(), OFF).await;
        session.private.write("markers", "not a directory");
        session.connect_and_keep("home").await;
        if let Some(settings) = settings {
            session.save("cafe", settings);
        }
        session.dns.set_polkit(polkit);
        session.connect("cafe").await;
        assert!(session.netui.app.status_is_error());
        assert_eq!(session.dns.mode_in_use(), "no");
        session.dns.set_polkit(Polkit::Allows);

        session.forget("cafe").await;
        assert_eq!(session.status(), ("Network cafe forgotten", false));
        assert_eq!(session.dns.mode_in_use(), "no");
        session.forget("home").await;
        assert_eq!(session.status(), RESET);
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
    }
}

/// What is written down can be about the network before, with the same mode.
#[tokio::test]
async fn an_outdated_file_does_not_cost_another_network_its_mode() {
    let mut session = Session::with_home(unmanaged(), Script::default(), STRICT).await;
    session.connect_and_keep("home").await;
    let written = session.private.read(KEPT_MODE);
    let markers = session.private.location().1.join("markers");
    let allow = |mode| fs::set_permissions(&markers, Permissions::from_mode(mode)).expect("mode");
    allow(0o500);
    session.save("cafe", STRICT);
    session.connect_and_keep("cafe").await;
    let is_outdated = session.private.read(KEPT_MODE) == written;
    // Or the directory cannot be removed after the test.
    allow(0o700);
    assert!(is_outdated);

    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    assert_eq!(session.dns.mode_in_use(), "yes");
}

/// The same for a mode that needs no question, because it was kept before.
#[tokio::test]
async fn a_kept_mode_that_is_refused_leaves_that_of_the_other_network() {
    let mut session = Session::with_home(unmanaged(), Script::default(), OFF).await;
    session.private.write("markers", "not a directory");
    session.connect_and_keep("home").await;
    session.save("cafe", STRICT);
    session.connect_and_keep("cafe").await;
    session.dns.set_polkit(Polkit::Denies);
    session.connect("home").await;
    assert!(session.netui.app.status_is_error());
    assert_eq!(session.dns.mode_in_use(), "yes");
    session.dns.set_polkit(Polkit::Allows);

    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    session.forget("cafe").await;
    let reset = "Network cafe forgotten, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

/// The profile may still be there, so netui must not say that it is gone.
#[tokio::test]
async fn a_directory_that_cannot_be_read_is_not_an_empty_one() {
    let mut session = Session::with_home(Setup::default(), Script::default(), STRICT).await;
    session.connect_and_keep("home").await;
    let profiles = session.private.location().1.join("run");
    let allow = |mode| fs::set_permissions(&profiles, Permissions::from_mode(mode)).expect("mode");
    allow(0o000);
    let is_root = fs::read_dir(&profiles).is_ok();

    session.forget("home").await;

    // Or the directory cannot be removed after the test.
    allow(0o755);
    if is_root {
        return;
    }
    let shown = "Error: Not confirmed that the profile of home was removed on wlan3: backend \
                 operation failed: cannot look for a kept profile: Permission denied (os error \
                 13). Network forgotten";
    assert_eq!(session.status(), (shown, true));
    assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
}

/// Someone can take minutes to type the password for the profile on another adapter.
#[tokio::test]
async fn netui_looks_at_a_mode_again_right_before_resetting_it() {
    for is_on_trial in [true, false] {
        let mut session = with_mode().await;
        moves_to_wlan4(&mut session).await;
        session.private.write(&file_on_wlan4(), "");
        session
            .helper()
            .change(|script| script.polkit = Polkit::Waits);
        let calls = session.dns.calls();
        session.start_forgetting("home");
        soon("polkit asks", || session.helper().is_asking()).await;

        // Until nobody has typed it in time, another netui tries a mode, or keeps one for `cafe`.
        let marker = "markers/unkept-dot-wlan3";
        let file = File::open(session.private.location().1.join(marker)).expect("a marker");
        if is_on_trial {
            file.try_lock().expect("the lock of the other netui");
        } else {
            let kept = session.private.read(KEPT_MODE);
            let (home, cafe) = ("[104,111,109,101]", "[99,97,102,101]");
            assert!(kept.contains(home), "{kept}");
            session.private.write(KEPT_MODE, &kept.replace(home, cafe));
        }
        session.until_action_ends().await;

        let status = if is_on_trial {
            "Error: Not certain if removed on wlan4 and wlan3: profile of home. Network \
             forgotten. The log says why"
        } else {
            "Error: Not confirmed that the profile of home was removed on wlan4: timed out: \
             netui-helper did not answer. Network forgotten"
        };
        assert_eq!(session.status(), (status, true));
        assert_eq!(session.dns.calls(), calls);
        assert_eq!(session.dns.mode_in_use(), "no");
    }
}

/// If its user does not keep it, that netui brings the mode of `home` back.
#[tokio::test]
async fn a_mode_that_another_netui_has_on_trial_is_left_alone() {
    let mut session = with_mode().await;
    let marker = "markers/unkept-dot-wlan3";
    let file = File::open(session.private.location().1.join(marker)).expect("a marker");
    file.try_lock().expect("the lock of the other netui");
    let calls = session.dns.calls();

    session.forget("home").await;

    let on_trial = "Error: Not confirmed that the profile of home was removed on wlan3: another \
                    netui has a mode on trial there. Network forgotten";
    assert_eq!(session.status(), (on_trial, true));
    assert_eq!(session.dns.calls(), calls);
    assert_ne!(session.private.read(KEPT_MODE), "");
}

/// The adapter was unplugged, and its mode is gone with it.
#[tokio::test]
async fn the_mode_of_an_adapter_that_is_gone_does_not_matter() {
    let mut session = with_mode().await;
    let kept = session.private.read(KEPT_MODE);
    session.private.write("markers/kept-dot-wlan9", &kept);

    session.forget("home").await;

    assert_eq!(session.status(), RESET);

    // This netui has set it itself.
    let mut session = with_mode().await;
    moves_to_wlan4(&mut session).await;
    let link = session.private.location().1.join("net/wlan3");
    fs::remove_dir_all(link).expect("a link");
    let calls = session.dns.calls();
    session.forget("home").await;
    assert_eq!(session.status(), NOTHING_KEPT);
    assert_eq!(session.dns.calls(), calls);
}

/// Forgetting is not a trial, so netui does not wait for it.
#[tokio::test]
async fn quitting_does_not_wait_for_the_removal() {
    let mut session = with_profile().await;
    session
        .helper()
        .change(|script| script.polkit = Polkit::Waits);
    session.start_forgetting("home");
    soon("polkit asks", || session.helper().is_asking()).await;

    session.press(KeyCode::Char('q'));

    assert!(session.netui.app.should_quit());
}
