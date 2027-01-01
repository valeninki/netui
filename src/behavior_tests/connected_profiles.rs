//! Profiles of the Wi-Fi network that is connected, which are applied as soon as they are saved.
//! `profiles.rs` is about what they have in common with those of a network that netui joins.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use netui_helper::Profile;
use std::time::Duration;

use super::{
    dns_over_tls::iwd_joins,
    list_networks,
    mock_bus::{
        PrivateBus,
        dns::{OTHER_SERVER, PROFILE_SERVER, Polkit, Setup},
        helper::{Reply, Script},
        iwd::{network, network_path, station},
        wpa_supplicant::{Bss, MockWpaSupplicant},
    },
    session::{DEFAULTS, EVERYTHING, STRICT, Session, Settings, TIMEOUTS, listed, soon},
    unkept::{GLOBAL, OFF, someone_sets, unmanaged},
};
use crate::{
    Netui,
    app::InputMode,
    event::{BackendEvent, KeepQuestion},
};

const APPLY: &str = "Apply home, connected to home";
const KEPT: &str = "Wi-Fi home, 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict kept on wlan3";
const REMOVED: &str =
    "Wi-Fi home, profile removed, /etc/systemd/network/20-wifi.network applies on wlan3";
const AS_BEFORE: &str = "Still connected to home, with the settings from before";
const LOST: &str = "wlan3 is no longer connected to home";
const MARKER: &str = "markers/unkept-dot-wlan3";

const SERVERS: Settings = Settings {
    dns_servers: "9.9.9.9",
    ..DEFAULTS
};

/// `home` is connected, but not through this netui.
async fn at_home(setup: Setup, script: impl Into<Option<Script>>) -> Session {
    let networks = vec![
        network("home", "psk", -4000).connected(),
        network("cafe", "psk", -4000).known(),
    ];
    Session::with_networks(setup, script, networks).await
}

/// Fails if netui does not ask about the profile.
async fn save_until_asked(session: &mut Session, settings: Settings) -> KeepQuestion {
    session.save("home", settings);
    session.until_asked().await
}

async fn answer(session: &mut Session, key: KeyCode) {
    session.press(key);
    until_action_ends(session).await;
}

async fn save_and_keep(session: &mut Session, settings: Settings) {
    save_until_asked(session, settings).await;
    answer(session, KeyCode::Char('y')).await;
}

/// Fails if netui asks about the profile.
async fn save(session: &mut Session, settings: Settings) {
    session.save("home", settings);
    until_action_ends(session).await;
}

/// Also checks that netui does not claim to have joined anything.
async fn until_action_ends(session: &mut Session) {
    session.until_action_ends().await;
    let status = session.status().0;
    assert!(!status.contains("Connected to"), "{status}");
    assert_eq!(session.last_log(), status);
}

/// What the editor shows. Closes it again.
fn shown(session: &mut Session) -> Profile {
    let target = session.netui.app.begin_config_edit().expect("a row");
    assert_eq!(target.display_name(), "home");
    let profile = session
        .netui
        .app
        .edit_config()
        .profile()
        .expect("a profile");
    session.press(KeyCode::Esc);
    profile
}

/// netui has neither joined nor left a network.
fn assert_same_connection(session: &Session) {
    assert!(session.is_connected());
    assert_eq!(session.iwd.calls(), [""; 0]);
}

// ---------------------------------------------------------------------------
// Through networkd
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_saved_profile_is_in_use_at_once_and_stays_after_a_y() {
    let mut session = at_home(Setup::default(), Script::default()).await;

    session.save("home", EVERYTHING);
    assert_eq!(session.status(), ("Applying the profile of home...", false));
    let question = session.until_asked().await;

    assert_eq!(session.helper().calls(), [APPLY]);
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    assert!(question.doubts.is_empty());
    let screen = session.screen(100, 24);
    assert!(screen.contains("Network: \"home\""), "{screen}");

    answer(&mut session, KeyCode::Char('y')).await;

    assert_eq!(session.status(), (KEPT, false));
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    assert_eq!(shown(&mut session), EVERYTHING.profile());
    assert_same_connection(&session);
    // The mode belongs into the profile there.
    assert_eq!(session.dns.calls(), [""; 0]);

    // The next connection uses it like any other.
    session.disconnect("home").await;
    session.connect("home").await;
    let in_use = KEPT
        .replace("Wi-Fi", "Connected to")
        .replace("kept", "in use");
    assert_eq!(session.status(), (in_use.as_str(), false));
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
}

#[tokio::test]
async fn the_profile_of_a_network_that_is_not_connected_waits_for_the_next_connection() {
    let mut session = at_home(Setup::default(), Script::default()).await;

    session.save("cafe", STRICT);

    let saved = "Profile saved, not in use until you connect again";
    assert_eq!(session.status(), (saved, false));
    assert!(!session.netui.app.is_busy());
    session.netui.app.begin_config_edit().expect("a row");
    let shown = session
        .netui
        .app
        .edit_config()
        .profile()
        .expect("a profile");
    assert_eq!(shown, STRICT.profile());
    session.press(KeyCode::Esc);
    session.assert_no_more_events().await;
    assert_eq!(session.helper().calls(), [""; 0]);

    session.connect_and_keep("cafe").await;
    assert_eq!(session.profile_of("cafe"), Some(STRICT.profile()));
}

#[tokio::test]
async fn a_kept_profile_is_only_checked_when_it_is_saved_again() {
    let mut session = at_home(Setup::default(), Script::default()).await;
    save_and_keep(&mut session, EVERYTHING).await;

    save(&mut session, EVERYTHING).await;

    let in_use = KEPT.replace("kept", "in use");
    assert_eq!(session.status(), (in_use.as_str(), false));
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);

    session
        .dns
        .change(|setup| setup.earlier_file = Some("/etc/systemd/network/00-lan.network"));
    save(&mut session, EVERYTHING).await;
    let not_in_use = "Error: Profile not in use: systemd-networkd uses \
                      /etc/systemd/network/00-lan.network instead. Wi-Fi home";
    assert_eq!(session.status(), (not_in_use, true));
}

const REVERT: &str = "To undo that, run: resolvectl revert wlan3";

#[tokio::test]
async fn a_setting_of_resolvectl_is_named_as_the_reason() {
    let setup = Setup {
        runtime_servers: Some(OTHER_SERVER),
        runtime_mode: Some("no"),
        ..Setup::default()
    };
    let mut session = at_home(setup, Script::default()).await;

    save(&mut session, EVERYTHING).await;

    let undone = format!(
        "Error: Profile undone: wlan3 has other DNS servers and the DoT mode \"no\", set with \
         resolvectl. {REVERT}. {AS_BEFORE}"
    );
    assert_eq!(session.status(), (undone.as_str(), true));
    assert_eq!(session.profile_of("home"), None);
    assert_same_connection(&session);
}

#[tokio::test]
async fn a_setting_of_resolvectl_that_came_later_is_named_for_a_kept_profile() {
    let mut session = at_home(Setup::default(), Script::default()).await;
    save_and_keep(&mut session, EVERYTHING).await;

    session
        .dns
        .change(|setup| setup.runtime_mode = Some("opportunistic"));
    save(&mut session, EVERYTHING).await;

    let not_in_use = format!(
        "Error: Profile not in use: wlan3 has the DoT mode \"opportunistic\", set with \
         resolvectl. {REVERT}. Wi-Fi home"
    );
    assert_eq!(session.status(), (not_in_use.as_str(), true));
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));

    // So it is applied again, and the same values are no problem.
    session.dns.change(|setup| {
        setup.runtime_mode = Some("yes");
        setup.runtime_servers = Some(PROFILE_SERVER);
    });
    save_and_keep(&mut session, EVERYTHING).await;
    assert_eq!(session.status(), (KEPT, false));
    save(&mut session, EVERYTHING).await;
    let in_use = KEPT.replace("kept", "in use");
    assert_eq!(session.status(), (in_use.as_str(), false));
}

#[tokio::test]
async fn a_setting_of_resolvectl_that_the_profile_leaves_alone_is_no_problem() {
    let setup = Setup {
        runtime_servers: Some(OTHER_SERVER),
        ..Setup::default()
    };
    let mut session = at_home(setup, Script::default()).await;

    let question = save_until_asked(&mut session, STRICT).await;

    assert_eq!(question.doubts, Vec::<String>::new());
}

#[tokio::test]
async fn a_profile_that_is_undone_leaves_the_connection_with_the_one_before() {
    for before in [None, Some(SERVERS)] {
        for (key, reason) in [
            (Some(KeyCode::Char('n')), "Profile undone"),
            (Some(KeyCode::Esc), "Profile undone"),
            (None, "Error: Profile undone, nobody kept it within 1 s"),
        ] {
            let mut session = at_home(Setup::default(), Script::default()).await;
            if let Some(before) = before {
                save_and_keep(&mut session, before).await;
            }

            save_until_asked(&mut session, EVERYTHING).await;
            match key {
                Some(key) => answer(&mut session, key).await,
                None => until_action_ends(&mut session).await,
            }

            let status = format!("{reason}. {AS_BEFORE}");
            assert_eq!(session.status(), (status.as_str(), key.is_none()));
            assert_eq!(session.profile_of("home"), before.map(Settings::profile));
            let expected = before.unwrap_or(DEFAULTS).profile();
            assert_eq!(shown(&mut session), expected);
            assert_same_connection(&session);
        }
    }
}

#[tokio::test]
async fn a_profile_that_is_not_in_use_is_undone_without_asking() {
    let setup = Setup {
        address_state: "configuring",
        ..Setup::default()
    };
    let mut session = at_home(setup, Script::default()).await;

    save(&mut session, EVERYTHING).await;

    let undone =
        format!("Error: Profile undone: systemd-networkd has not set 192.0.2.10/24. {AS_BEFORE}");
    assert_eq!(session.status(), (undone.as_str(), true));
    assert_eq!(session.profile_of("home"), None);
    assert_eq!(shown(&mut session), Profile::default());
    assert_same_connection(&session);
}

/// netui claims that the settings from before are in use only if it knows that.
#[tokio::test]
async fn a_profile_that_the_helper_does_not_apply_leaves_the_one_before() {
    let cases = [
        (
            Script {
                polkit: Polkit::Denies,
                ..Script::default()
            },
            "Not authorized: polkit does not allow it",
            true,
        ),
        (
            Script {
                polkit: Polkit::HasNoAgent,
                ..Script::default()
            },
            "authorization needed, but no polkit agent is running",
            true,
        ),
        (
            Script {
                apply: Reply::Fails("systemd-networkd did not answer"),
                ..Script::default()
            },
            "systemd-networkd did not answer",
            false,
        ),
        // It was applied, but netui cannot know.
        (
            Script {
                apply: Reply::WorksSilently,
                ..Script::default()
            },
            "timed out: netui-helper did not answer",
            true,
        ),
    ];
    for (script, reason, is_known) in cases {
        let mut session = at_home(Setup::default(), Script::default()).await;
        save_and_keep(&mut session, SERVERS).await;
        session.helper().change(|now| *now = script);

        save(&mut session, EVERYTHING).await;

        let state = if is_known {
            AS_BEFORE
        } else {
            "Still connected to home"
        };
        let refused = format!("Error: Profile of home not applied: {reason}. {state}");
        assert_eq!(session.status(), (refused.as_str(), true));
        assert_eq!(session.profile_of("home"), Some(SERVERS.profile()));
        assert_eq!(shown(&mut session), SERVERS.profile());
        assert_same_connection(&session);

        // Only what is not certain is forgotten.
        session.helper().change(|now| *now = Script::default());
        if is_known {
            save(&mut session, SERVERS).await;
        } else {
            save_and_keep(&mut session, SERVERS).await;
        }
        assert!(!session.netui.app.status_is_error());
    }

    let mut session = at_home(Setup::default(), None).await;
    save(&mut session, STRICT).await;
    let refused =
        format!("Error: Profile of home not applied: netui-helper is not installed. {AS_BEFORE}");
    assert_eq!(session.status(), (refused.as_str(), true));
    // resolved would refuse it there.
    assert_eq!(session.dns.calls(), [""; 0]);
}

#[tokio::test]
async fn escape_takes_back_the_question_for_a_password() {
    let mut session = at_home(
        Setup::default(),
        Script {
            polkit: Polkit::Waits,
            ..Script::default()
        },
    )
    .await;
    session.save("home", EVERYTHING);
    soon("polkit asks", || session.helper().is_asking()).await;

    answer(&mut session, KeyCode::Esc).await;

    let canceled = format!("Applying the profile of home canceled. {AS_BEFORE}");
    assert_eq!(session.status(), (canceled.as_str(), false));
    assert!(!session.helper().is_asking());
    assert_eq!(session.profile_of("home"), None);
    assert_same_connection(&session);
}

#[tokio::test]
async fn an_address_that_iwd_would_set_too_is_refused() {
    for (configures, reason) in [
        (
            Some(true),
            "iwd sets addresses and DNS servers itself (EnableNetworkConfiguration=true in its \
             main.conf), so the profile can only change DoT",
        ),
        (None, "iwd does not say whether it sets addresses itself"),
    ] {
        for settings in [EVERYTHING, SERVERS] {
            let mut session = at_home(Setup::default(), Script::default()).await;
            session.iwd.set_configures_network(configures);

            save(&mut session, settings).await;

            let refused = format!(
                "Error: Profile of home not applied: backend operation is not available: \
                 {reason}. {AS_BEFORE}"
            );
            assert_eq!(session.status(), (refused.as_str(), true));
            assert_eq!(session.helper().calls(), [""; 0]);
            assert_eq!(shown(&mut session), Profile::default());

            save_and_keep(&mut session, STRICT).await;
            assert!(!session.netui.app.status_is_error());
        }
    }
}

// ---------------------------------------------------------------------------
// Through resolved
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_link_that_networkd_does_not_manage_can_only_have_a_mode() {
    for networkd_runs in [true, false] {
        let setup = Setup {
            networkd_runs,
            ..unmanaged()
        };
        let mut session = at_home(setup, None).await;
        for settings in [EVERYTHING, SERVERS] {
            save(&mut session, settings).await;

            let refused = format!(
                "Error: Profile of home not applied: systemd-networkd does not manage wlan3, so \
                 netui cannot set an address, gateway or DNS servers. {AS_BEFORE}"
            );
            assert_eq!(session.status(), (refused.as_str(), true));
            assert_eq!(session.dns.calls(), [""; 0]);
            assert_eq!(shown(&mut session), Profile::default());
        }

        save_until_asked(&mut session, STRICT).await;
        assert_eq!(session.dns.mode_in_use(), "yes");
        // For the next netui, if this one is killed now.
        assert_ne!(session.private.read(MARKER), "");
        answer(&mut session, KeyCode::Char('y')).await;

        let kept = "Wi-Fi home, DoT strict kept on wlan3";
        assert_eq!(session.status(), (kept, false));
        assert_eq!(session.private.read(MARKER), "");
        assert_eq!(shown(&mut session), STRICT.profile());

        // Saving it again only checks it.
        save(&mut session, STRICT).await;
        let in_use = "Wi-Fi home, DoT strict in use on wlan3";
        assert_eq!(session.status(), (in_use, false));
        assert_eq!(session.dns.calls(), [r#"resolved "yes""#]);
        assert_same_connection(&session);

        session.connect("cafe").await;
        let reset = "Connected to cafe, DoT reset to default on wlan3";
        assert_eq!(session.status(), (reset, false));
        session.connect("home").await;
        let in_use = "Connected to home, DoT strict in use on wlan3";
        assert_eq!(session.status(), (in_use, false));
    }
}

#[tokio::test]
async fn a_kept_mode_that_is_gone_is_applied_the_next_time() {
    let mut session = at_home(unmanaged(), None).await;
    save_and_keep(&mut session, STRICT).await;
    someone_sets(&session.private, "no").await;

    save(&mut session, STRICT).await;
    let gone = "Error: Profile not in use: systemd-resolved uses the mode \"no\" instead. \
                Wi-Fi home";
    assert_eq!(session.status(), (gone, true));

    save_and_keep(&mut session, STRICT).await;
    assert_eq!(session.dns.mode_in_use(), "yes");
}

#[tokio::test]
async fn a_mode_that_is_undone_leaves_the_connection_with_the_one_before() {
    for before in [DEFAULTS, STRICT] {
        for (key, reason) in [
            (Some(KeyCode::Char('n')), "Profile undone"),
            (None, "Error: Profile undone, nobody kept it within 1 s"),
        ] {
            let mut session = at_home(unmanaged(), None).await;
            if before.profile() != Profile::default() {
                save_and_keep(&mut session, before).await;
            }
            let mode = session.dns.mode_in_use();

            save_until_asked(&mut session, OFF).await;
            assert_eq!(session.dns.mode_in_use(), "no");
            match key {
                Some(key) => answer(&mut session, key).await,
                None => until_action_ends(&mut session).await,
            }

            let status = format!("{reason}. {AS_BEFORE}");
            assert_eq!(session.status(), (status.as_str(), key.is_none()));
            assert_eq!(session.dns.mode_in_use(), mode);
            assert_eq!(shown(&mut session), before.profile());
            assert_eq!(session.private.read(MARKER), "");
            assert_same_connection(&session);
        }
    }
}

#[tokio::test]
async fn a_mode_that_is_refused_or_canceled_leaves_the_one_before() {
    let setup = Setup {
        polkit: Polkit::Denies,
        ..unmanaged()
    };
    let mut session = at_home(setup, None).await;
    save(&mut session, STRICT).await;
    let refused = format!(
        "Error: DoT not set to strict: authorization denied or polkit not running. {AS_BEFORE}"
    );
    assert_eq!(session.status(), (refused.as_str(), true));
    assert_eq!(shown(&mut session), Profile::default());

    session.dns.set_polkit(Polkit::Waits);
    session.save("home", STRICT);
    soon("polkit asks", || session.dns.calls().len() == 2).await;
    answer(&mut session, KeyCode::Esc).await;
    assert_eq!(session.dns.type_password().await, 0);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(shown(&mut session), Profile::default());
    assert_same_connection(&session);
}

#[tokio::test]
async fn quitting_undoes_the_profile_first() {
    let control_c = || Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    // Nobody else would do it.
    let mut session = at_home(unmanaged(), None).await;
    save_until_asked(&mut session, OFF).await;
    session.netui.handle_terminal_event(control_c());
    assert!(!session.netui.app.should_quit());
    until_action_ends(&mut session).await;
    assert!(session.netui.app.should_quit());
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(session.private.read(MARKER), "");
    assert_same_connection(&session);

    // The helper does it.
    let mut session = at_home(Setup::default(), Script::default()).await;
    save_until_asked(&mut session, EVERYTHING).await;
    session.netui.handle_terminal_event(control_c());
    assert!(session.netui.app.should_quit());
    session.netui = Netui::new(session.netui.actions.bus.clone());
    soon("the helper undoes it", || !session.helper().has_trial()).await;
    assert_eq!(session.profile_of("home"), None);
}

/// It would otherwise replace the mode that the user has just saved, or never happen.
#[tokio::test]
async fn a_reset_that_is_still_running_comes_first() {
    let mut session = at_home(unmanaged(), None).await;
    session.connect("cafe").await;
    session.refresh().await;
    session.save("cafe", STRICT);
    session.until_asked().await;
    answer(&mut session, KeyCode::Char('y')).await;
    session.restart_with(crate::backend::bus::Timeouts {
        authorize: Duration::from_secs(60),
        ..TIMEOUTS
    });
    session.dns.set_polkit(Polkit::Waits);
    session.start_connection("home");
    session.until_action_ends().await;
    assert_eq!(session.status(), ("DoT pending. Connected to home", false));
    let calls = session.dns.calls().len() + 1;
    soon("netui resets the mode", || {
        session.dns.calls().len() == calls
    })
    .await;
    session.refresh().await;

    session.save("home", OFF);
    session.assert_no_more_events().await;
    assert_eq!(session.dns.calls().len(), calls);
    session.dns.set_polkit(Polkit::Allows);
    assert_eq!(session.dns.type_password().await, 1);
    session.until_asked().await;
    answer(&mut session, KeyCode::Char('n')).await;

    // Not the mode of the other network.
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert!(!session.netui.app.status_is_error());
}

// ---------------------------------------------------------------------------
// If the adapter has left the network
// ---------------------------------------------------------------------------

/// The list still shows it as connected.
#[tokio::test]
async fn nothing_is_sent_if_the_network_is_not_connected_any_more() {
    for setup in [Setup::default(), unmanaged()] {
        for has_joined_another in [true, false] {
            for is_late in [false, true] {
                let mut session = at_home(setup.clone(), Script::default()).await;
                if is_late {
                    // iwd says that it is connected, and the adapter leaves right after that.
                    session.iwd.delay("Connected", Duration::from_millis(300));
                    session.save("home", STRICT);
                    // Until netui has asked iwd.
                    session
                        .assert_no_event_for(Duration::from_millis(150))
                        .await;
                }
                if has_joined_another {
                    iwd_joins(&session, "cafe").await;
                } else {
                    session.iwd.lose(&network_path(3, "home", "psk"));
                }
                if !is_late {
                    session.save("home", STRICT);
                }
                until_action_ends(&mut session).await;

                let refused = format!("Error: Profile of home not applied: {LOST}. Wi-Fi home");
                assert_eq!(session.status(), (refused.as_str(), true));
                assert_eq!(session.helper().calls(), [""; 0]);
                assert_eq!(session.dns.calls(), [""; 0]);
                assert_eq!(session.private.read(MARKER), "");
                assert_eq!(shown(&mut session), Profile::default());
            }
        }
    }
}

/// The settings from before may be gone then: iwd reverts the link when the connection drops.
#[tokio::test]
async fn a_connection_that_is_back_does_not_count_as_never_lost() {
    for setup in [Setup::default(), unmanaged()] {
        let mut session = at_home(setup, Script::default()).await;
        iwd_joins(&session, "cafe").await;
        // iwd says that it is not connected, and the adapter comes back right after that.
        session.iwd.delay("Connected", Duration::from_millis(300));
        session.save("home", STRICT);
        session
            .assert_no_event_for(Duration::from_millis(150))
            .await;
        iwd_joins(&session, "home").await;
        until_action_ends(&mut session).await;

        let refused = format!("Error: Profile of home not applied: {LOST}. Wi-Fi home");
        assert_eq!(session.status(), (refused.as_str(), true));
    }

    // It was lost and is back before resolved refuses the mode.
    let mut session = at_home(unmanaged(), None).await;
    save_and_keep(&mut session, OFF).await;
    someone_sets(&session.private, "").await;
    session.dns.set_polkit(Polkit::Denies);
    save(&mut session, STRICT).await;
    let refused = "Error: DoT not set to strict: authorization denied or polkit not running. \
                   Still connected to home";
    assert_eq!(session.status(), (refused, true));
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[tokio::test]
async fn a_mode_does_not_stay_on_a_network_that_was_joined_while_polkit_asked() {
    let mut session = at_home(unmanaged(), None).await;
    session.dns.set_polkit(Polkit::Waits);
    session.save("home", OFF);
    soon("polkit asks", || session.dns.calls().len() == 1).await;

    iwd_joins(&session, "cafe").await;
    session.dns.set_polkit(Polkit::Allows);
    assert_eq!(session.dns.type_password().await, 1);
    until_action_ends(&mut session).await;

    let undone = format!("Error: Profile undone: {LOST}. Wi-Fi home");
    assert_eq!(session.status(), (undone.as_str(), true));
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[tokio::test]
async fn an_answer_counts_only_for_the_network_of_the_question() {
    // The mode belongs to the link, whatever it is connected to.
    let mut session = at_home(unmanaged(), None).await;
    save_until_asked(&mut session, OFF).await;
    iwd_joins(&session, "cafe").await;
    answer(&mut session, KeyCode::Char('y')).await;
    let undone = format!("Error: Profile undone: {LOST}. Wi-Fi home");
    assert_eq!(session.status(), (undone.as_str(), true));
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(session.private.read("markers/kept-dot-wlan3"), "");
    assert_eq!(shown(&mut session), Profile::default());

    // networkd uses the profile for its own network only, as if it had dropped after joining.
    let mut session = at_home(Setup::default(), Script::default()).await;
    save_until_asked(&mut session, EVERYTHING).await;
    iwd_joins(&session, "cafe").await;
    answer(&mut session, KeyCode::Char('y')).await;
    let kept = format!("Error: Profile kept, but not in use: {LOST}. Wi-Fi home");
    assert_eq!(session.status(), (kept.as_str(), true));
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    assert_eq!(session.profile_of("cafe"), None);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(shown(&mut session), EVERYTHING.profile());

    // And netui does not say that the connection is still there.
    for (setup, settings) in [(Setup::default(), EVERYTHING), (unmanaged(), OFF)] {
        let mut session = at_home(setup, Script::default()).await;
        save_until_asked(&mut session, settings).await;
        iwd_joins(&session, "cafe").await;
        answer(&mut session, KeyCode::Char('n')).await;
        assert_eq!(session.status(), ("Profile undone. Wi-Fi home", false));
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
        assert_eq!(session.profile_of("home"), None);
    }
}

/// Off is kept for `home`, Strict is on trial there, and the adapter moves to `cafe`.
async fn moved_away(is_connecting: bool) -> Session {
    let mut session = at_home(unmanaged(), None).await;
    save_and_keep(&mut session, OFF).await;
    if is_connecting {
        session.disconnect("home").await;
        session.refresh().await;
        session.save("home", STRICT);
        session.connect_until_asked("home").await;
    } else {
        save_until_asked(&mut session, STRICT).await;
    }
    iwd_joins(&session, "cafe").await;
    session
}

/// The mode that was kept for `home` is not for `cafe`.
#[tokio::test]
async fn undoing_does_not_set_the_mode_of_a_network_that_the_adapter_has_left() {
    for is_connecting in [false, true] {
        for key in [Some('y'), Some('n'), None] {
            for is_lost in [false, true] {
                let mut session = moved_away(is_connecting).await;
                if is_lost {
                    // As if iwd had reverted the link.
                    someone_sets(&session.private, "").await;
                }
                let calls = session.dns.calls().len();
                if let Some(key) = key {
                    session.press(KeyCode::Char(key));
                }
                session.until_action_ends().await;

                assert_eq!(session.dns.mode_in_use(), GLOBAL);
                let sent = session.dns.calls()[calls..].to_vec();
                let expected = if is_lost {
                    vec![]
                } else {
                    vec![r#"resolved """#]
                };
                assert_eq!(sent, expected);
                for marker in [MARKER, "markers/kept-dot-wlan3"] {
                    assert_eq!(session.private.read(marker), "", "{marker}");
                }

                // Nothing is left to reset, and `home` still has its own.
                session.refresh().await;
                session.connect("cafe").await;
                assert_eq!(session.status(), ("Connected to cafe", false));
                session.save("home", OFF);
                session.connect("home").await;
                let in_use = "Connected to home, DoT off in use on wlan3";
                assert_eq!(session.status(), (in_use, false));
            }
        }
    }
}

/// Then the adapter is most likely still there.
#[tokio::test]
async fn undoing_does_not_depend_on_an_answer_of_iwd() {
    let mut session = moved_away(false).await;
    session.iwd.silence("GetManagedObjects");
    answer(&mut session, KeyCode::Char('n')).await;
    assert_eq!(session.status().0, "Profile undone. Wi-Fi home");
    assert_eq!(session.dns.mode_in_use(), "no");
}

#[tokio::test]
async fn a_netui_that_ends_does_not_set_that_mode_either() {
    // iwd may hang as well, and the time is short.
    for (has_left, is_silent, mode) in [
        (true, false, GLOBAL),
        (false, false, "no"),
        (true, true, "no"),
    ] {
        let mut session = at_home(unmanaged(), None).await;
        // As with the real limits, one call could take all of the time.
        session.restart_with(crate::backend::bus::Timeouts {
            call: TIMEOUTS.exit,
            ..TIMEOUTS
        });
        save_and_keep(&mut session, OFF).await;
        save_until_asked(&mut session, STRICT).await;
        if has_left {
            iwd_joins(&session, "cafe").await;
        }
        if is_silent {
            session.iwd.silence("GetManagedObjects");
        }
        let marker = session.private.read(MARKER);
        let (unkept, bus) = (
            session.netui.actions.unkept.clone(),
            session.netui.actions.bus.clone(),
        );

        // On a signal.
        let undone = tokio::task::spawn_blocking(move || unkept.undo_at_once(&bus)).await;
        assert_eq!(undone.expect("no panic"), None);
        assert_eq!(session.dns.mode_in_use(), mode);
        session.press(KeyCode::Char('n'));
        session.until_action_ends().await;

        // After `kill -9`, by the next one.
        someone_sets(&session.private, "yes").await;
        session.private.write(MARKER, &marker);
        session.restart();
        session.clean_up().await;
        assert_eq!(session.dns.mode_in_use(), mode);
    }
}

/// Why iwd does not name the network of the adapter.
#[derive(Clone, Copy, Debug)]
pub enum Unclear {
    /// The signal drops for a moment.
    NotConnected,
    /// iwd has not found the adapter yet.
    NotListed,
    Refused,
    /// It takes longer than netui waits.
    Silent,
}

impl Unclear {
    pub const ALL: [Self; 3] = [Self::NotConnected, Self::NotListed, Self::Refused];

    pub async fn begin(self, session: &Session) {
        match self {
            Self::NotConnected => session.iwd.lose(&network_path(3, "home", "psk")),
            Self::NotListed => session.iwd.unplug(3).await,
            Self::Refused => session.iwd.fail("ConnectedNetwork", "Operation failed"),
            Self::Silent => {
                for name in ["GetManagedObjects", "Connected"] {
                    session.iwd.silence(name);
                }
            }
        }
    }

    /// iwd is back at `home`, without netui.
    pub async fn end(self, session: &Session) {
        let home = network("home", "psk", -4000).connected();
        match self {
            Self::NotConnected => session.iwd.discover(3, home).await,
            Self::NotListed => session.iwd.plug_in(station(3, vec![home])).await,
            Self::Refused | Self::Silent => {}
        }
    }
}

/// Presses `key`, which undoes the mode. polkit asks for a password then.
async fn undo_until_polkit_asks(session: &mut Session, key: char) {
    let calls = session.dns.calls().len();
    session.dns.set_polkit(Polkit::Waits);
    session.press(KeyCode::Char(key));
    soon("polkit asks", || session.dns.calls().len() > calls).await;
}

async fn type_password(session: &mut Session) {
    session.dns.set_polkit(Polkit::Allows);
    assert_eq!(session.dns.type_password().await, 1);
    until_action_ends(session).await;
}

/// iwd joins `home` again by itself, and what was kept is for that network.
#[tokio::test]
async fn undoing_goes_back_to_the_kept_mode_unless_iwd_names_another_network() {
    let lost = format!("Error: Profile undone: {LOST}. Wi-Fi home");
    let undone = format!("Profile undone. {AS_BEFORE}");
    for unclear in Unclear::ALL {
        for (key, status) in [('n', &undone), ('y', &lost)] {
            if key == 'y' && matches!(unclear, Unclear::Refused) {
                // The network is still connected, so the mode is kept.
                continue;
            }
            let mut session = at_home(unmanaged(), None).await;
            save_and_keep(&mut session, OFF).await;
            let kept = session.private.read("markers/kept-dot-wlan3");
            save_until_asked(&mut session, STRICT).await;

            unclear.begin(&session).await;
            undo_until_polkit_asks(&mut session, key).await;
            unclear.end(&session).await;
            type_password(&mut session).await;

            assert_eq!(session.dns.mode_in_use(), "no", "{unclear:?} {key}");
            assert_eq!(session.private.read("markers/kept-dot-wlan3"), kept);
            assert_eq!(session.private.read(MARKER), "");
            assert_eq!(session.status(), (status.as_str(), key == 'y'));
        }
    }
}

/// The next netui can be there before iwd has connected again. It leaves the mode for `home`.
#[tokio::test]
async fn so_does_a_netui_that_ends_and_the_next_one() {
    for unclear in Unclear::ALL {
        let mut session = at_home(unmanaged(), None).await;
        save_and_keep(&mut session, OFF).await;
        let kept = session.private.read("markers/kept-dot-wlan3");
        save_until_asked(&mut session, STRICT).await;
        let marker = session.private.read(MARKER);
        unclear.begin(&session).await;

        // On a signal.
        let (unkept, bus) = (
            session.netui.actions.unkept.clone(),
            session.netui.actions.bus.clone(),
        );
        let undone = tokio::task::spawn_blocking(move || unkept.undo_at_once(&bus)).await;
        assert_eq!(undone.expect("no panic"), None);
        assert_eq!(session.dns.mode_in_use(), "no", "{unclear:?}");
        assert_eq!(session.private.read("markers/kept-dot-wlan3"), kept);
        session.press(KeyCode::Char('n'));
        session.until_action_ends().await;

        // After `kill -9`, by the next one.
        someone_sets(&session.private, "yes").await;
        session.private.write(MARKER, &marker);
        session.private.write("markers/kept-dot-wlan3", &kept);
        session.restart();
        session.clean_up().await;
        unclear.end(&session).await;
        assert_eq!(session.dns.mode_in_use(), "no", "{unclear:?}");
        assert_eq!(session.private.read("markers/kept-dot-wlan3"), kept);
        assert_eq!(session.private.read(MARKER), "");
    }
}

/// The adapter can come back while polkit asks. The link then has the mode of no network.
#[tokio::test]
async fn netui_does_not_claim_the_settings_from_before_if_it_has_undone_more() {
    async fn comes_back(session: &mut Session) {
        session.iwd.lose(&network_path(3, "cafe", "psk"));
        session.iwd.lose(&network_path(3, "home", "psk"));
        Unclear::NotConnected.end(session).await;
        type_password(session).await;
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
    }

    let mut session = moved_away(false).await;
    undo_until_polkit_asks(&mut session, 'n').await;
    comes_back(&mut session).await;
    let undone = "Profile undone. Still connected to home";
    assert_eq!(session.status(), (undone, false));

    // Nobody types the password for the mode itself.
    let mut session = at_home(unmanaged(), None).await;
    save_and_keep(&mut session, OFF).await;
    let calls = session.dns.calls().len();
    session.dns.set_polkit(Polkit::Waits);
    session.save("home", STRICT);
    soon("polkit asks", || session.dns.calls().len() > calls).await;
    iwd_joins(&session, "cafe").await;
    soon("polkit asks again", || {
        session.dns.calls().len() > calls + 1
    })
    .await;
    comes_back(&mut session).await;
    let (status, is_error) = session.status();
    assert!(
        is_error && status.ends_with(". Still connected to home"),
        "{status}"
    );
}

/// iwd's objects stay the same then.
#[tokio::test]
async fn an_adapter_with_another_name_by_now_gets_no_profile() {
    for setup in [Setup::default(), unmanaged()] {
        let mut session = at_home(setup, Script::default()).await;
        session.iwd.rename(3, "wifi0");

        save(&mut session, STRICT).await;

        let refused = format!("Error: Profile of home not applied: {LOST}. Wi-Fi home");
        assert_eq!(session.status(), (refused.as_str(), true));
        assert_eq!(session.helper().calls(), [""; 0]);
        assert_eq!(session.dns.calls(), [""; 0]);
    }
}

#[tokio::test]
async fn a_connection_that_is_lost_during_the_check_is_named_as_the_reason() {
    let setup = Setup {
        address_state: "configuring",
        ..Setup::default()
    };
    let mut session = at_home(setup, Script::default()).await;
    session.save("home", EVERYTHING);
    session
        .apply_until(|event| {
            matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("Checking"))
        })
        .await;
    iwd_joins(&session, "cafe").await;
    until_action_ends(&mut session).await;

    let undone = format!("Error: Profile undone: {LOST}. Wi-Fi home");
    assert_eq!(session.status(), (undone.as_str(), true));
    assert_eq!(session.profile_of("home"), None);
}

#[tokio::test]
async fn a_kept_profile_is_not_reported_as_in_use_on_another_network() {
    for setup in [Setup::default(), unmanaged()] {
        let mut session = at_home(setup, Script::default()).await;
        save_and_keep(&mut session, STRICT).await;
        let calls = session.dns.calls();
        // The mode of the link stays, but it is not that of `home` any more.
        session.iwd.delay("Connected", Duration::from_millis(300));
        session.save("home", STRICT);
        session
            .assert_no_event_for(Duration::from_millis(150))
            .await;
        iwd_joins(&session, "cafe").await;
        until_action_ends(&mut session).await;

        let (status, is_error) = session.status();
        assert!(is_error && status.contains(LOST), "{status}");
        assert_eq!(session.dns.calls(), calls);
    }
}

// ---------------------------------------------------------------------------
// If it is not certain what the link uses
// ---------------------------------------------------------------------------

#[tokio::test]
async fn after_a_problem_with_undoing_the_defaults_are_applied_again() {
    let revert = Script {
        revert: Reply::Fails("No space left"),
        cannot_undo: true,
        ..Script::default()
    };
    let keep = Script {
        keep: Reply::Fails("No space left"),
        cannot_undo: true,
        ..Script::default()
    };
    let apply = Script {
        apply: Reply::Fails("No space left"),
        cannot_undo: true,
        ..Script::default()
    };
    for (script, key, status) in [
        (
            revert,
            Some('n'),
            "Problem with undoing the profile: No space left",
        ),
        (keep, Some('y'), "Profile not kept: No space left"),
        (apply, None, "Profile of home not applied: No space left"),
    ] {
        let mut session = at_home(Setup::default(), Script::default()).await;
        save_and_keep(&mut session, SERVERS).await;
        save_and_keep(&mut session, DEFAULTS).await;
        session.helper().change(|now| *now = script);

        session.save("home", STRICT);
        if let Some(key) = key {
            session.until_asked().await;
            session.press(KeyCode::Char(key));
        }
        until_action_ends(&mut session).await;
        let status = format!("Error: {status}. Still connected to home");
        assert_eq!(session.status(), (status.as_str(), true));
        assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
        assert_eq!(shown(&mut session), Profile::default());

        session.helper().change(|now| *now = Script::default());
        save_and_keep(&mut session, DEFAULTS).await;
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
    }
}

#[tokio::test]
async fn after_a_mode_that_could_not_be_undone_the_kept_one_is_applied_again() {
    let mut session = at_home(unmanaged(), None).await;
    save_and_keep(&mut session, STRICT).await;
    save_until_asked(&mut session, OFF).await;
    session.dns.set_polkit(Polkit::Denies);
    answer(&mut session, KeyCode::Char('n')).await;
    let failed = "Error: Not confirmed that the profile was undone: authorization denied or \
                  polkit not running. Still connected to home";
    assert_eq!(session.status(), (failed, true));
    assert_eq!(session.dns.mode_in_use(), "no");
    assert_eq!(shown(&mut session), STRICT.profile());

    session.dns.set_polkit(Polkit::Allows);
    save_and_keep(&mut session, STRICT).await;
    assert_eq!(session.dns.mode_in_use(), "yes");

    // Nobody has allowed the other one in time, so nothing has changed.
    session.dns.set_polkit(Polkit::Waits);
    save(&mut session, OFF).await;
    let failed = format!(
        "Error: DoT not confirmed: timed out: systemd-resolved did not answer. {AS_BEFORE}"
    );
    assert_eq!(session.status(), (failed.as_str(), true));
    save(&mut session, STRICT).await;
    let in_use = "Wi-Fi home, DoT strict in use on wlan3";
    assert_eq!(session.status(), (in_use, false));
}

/// The user has pressed y, so the next connection has to use that profile, and not the default
/// settings.
#[tokio::test]
async fn a_profile_that_may_have_been_kept_is_applied_again_by_the_next_connection() {
    for keep in [Reply::WorksSilently, Reply::Crashes] {
        let mut session = at_home(Setup::default(), Script::default()).await;
        session.helper().change(|script| script.keep = keep);
        save_and_keep(&mut session, STRICT).await;
        let (status, is_error) = session.status();
        let unconfirmed = "Not confirmed that the profile was kept";
        assert!(is_error && status.contains(unconfirmed), "{status}");
        session.helper().change(|now| *now = Script::default());

        session.disconnect("home").await;
        let question = session.connect_and_keep("home").await;

        assert_eq!(question.settings, "DoT strict");
        let kept = "Connected to home, DoT strict kept on wlan3";
        assert_eq!(session.status(), (kept, false));
        assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
    }
}

/// netui does not know what was kept before it was started, and must not replace it. Here it
/// cannot know, because the change was not kept.
#[tokio::test]
async fn the_next_connection_does_not_try_defaults_that_nobody_has_chosen() {
    let apply = Script {
        apply: Reply::Fails("No space left"),
        ..Script::default()
    };
    let keep = Script {
        keep: Reply::Fails("No space left"),
        ..Script::default()
    };
    let revert = Script {
        revert: Reply::Crashes,
        ..Script::default()
    };
    for (script, key) in [(apply, None), (keep, Some('y')), (revert, Some('n'))] {
        let mut session = at_home(Setup::default(), Script::default()).await;
        save_and_keep(&mut session, STRICT).await;
        session.dns.leave_on_trial("home");
        session.restart();
        session.helper().change(|now| *now = script);
        session.save("home", SERVERS);
        if let Some(key) = key {
            session.until_asked().await;
            session.press(KeyCode::Char(key));
        }
        until_action_ends(&mut session).await;
        assert!(session.netui.app.status_is_error());
        session.helper().change(|now| *now = Script::default());
        let calls = session.helper().calls();

        session.disconnect("home").await;
        session.connect("home").await;

        assert_eq!(session.helper().calls(), calls);
        assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
        let doubt = "Error: Not confirmed which profile is in use. Connected to home";
        assert_eq!(session.status(), (doubt, true));

        // Now somebody has.
        session.disconnect("home").await;
        session.refresh().await;
        session.save("home", DEFAULTS);
        session.connect_and_keep("home").await;
        assert_eq!(session.profile_of("home"), None);
        assert!(!session.netui.app.status_is_error());
    }
}

/// Without a profile, that is reset in any case. Then nothing is uncertain any more.
#[tokio::test]
async fn the_next_connection_resets_a_mode_that_could_not_be_undone() {
    let mut session = at_home(unmanaged(), None).await;
    save_until_asked(&mut session, STRICT).await;
    session.dns.set_polkit(Polkit::Denies);
    answer(&mut session, KeyCode::Char('n')).await;
    assert_eq!(session.dns.mode_in_use(), "yes");
    session.dns.set_polkit(Polkit::Allows);

    session.disconnect("home").await;
    session.connect("home").await;

    let reset = "Connected to home, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

/// resolved has taken the default mode, or may have, so it is not enough to say that it failed.
#[tokio::test]
async fn a_mode_that_may_be_in_use_is_undone() {
    const CANNOT_READ: &str =
        "backend operation failed: org.freedesktop.DBus.Error.Failed: Cannot read";
    let unreadable = |times| Setup {
        unreadable_after_mode: times,
        ..unmanaged()
    };
    let crash = |has_mode| Setup {
        crashes: Some(has_mode),
        ..unmanaged()
    };
    for (broken, reason, is_undone) in [
        (unreadable(1), CANNOT_READ, true),
        (unreadable(50), CANNOT_READ, false),
        (
            crash(true),
            "systemd-resolved ended without an answer",
            true,
        ),
        (
            crash(false),
            "systemd-resolved ended without an answer",
            true,
        ),
    ] {
        let mut session = at_home(unmanaged(), None).await;
        save_and_keep(&mut session, STRICT).await;
        session.dns.change(|setup| *setup = broken);

        save(&mut session, DEFAULTS).await;

        let status = if is_undone {
            format!("Error: DoT not confirmed: {reason}. {AS_BEFORE}")
        } else {
            format!(
                "Error: DoT not confirmed: {reason}. Not confirmed that the profile was undone: \
                 {reason}. Still connected to home"
            )
        };
        assert_eq!(session.status(), (status.as_str(), true));
        let mode = if is_undone { "yes" } else { GLOBAL };
        assert_eq!(session.dns.mode_in_use(), mode);
        assert_ne!(session.private.read(MARKER), "");
        assert_eq!(shown(&mut session), STRICT.profile());

        // So that it is not only checked.
        session.dns.fix();
        save_and_keep(&mut session, STRICT).await;
        assert_eq!(session.dns.mode_in_use(), "yes");
        assert_eq!(session.private.read(MARKER), "");
    }
}

// ---------------------------------------------------------------------------
// The default settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn saved_defaults_replace_a_profile_also_after_a_restart() {
    for (setup, settings) in [(Setup::default(), EVERYTHING), (unmanaged(), STRICT)] {
        for is_restarted in [false, true] {
            let mut session = at_home(setup.clone(), Script::default()).await;
            save_and_keep(&mut session, settings).await;
            if is_restarted {
                session.restart();
            }

            let question = save_until_asked(&mut session, DEFAULTS).await;
            assert_eq!(question.settings, "the default settings");
            answer(&mut session, KeyCode::Char('n')).await;
            let is_back = || session.dns.mode_in_use() == "yes";
            soon("resolved reads the profile", is_back).await;

            save_and_keep(&mut session, DEFAULTS).await;
            let kept = "Wi-Fi home, the default settings kept on wlan3";
            let status = if setup.managed { REMOVED } else { kept };
            assert_eq!(session.status(), (status, false));
            assert_eq!(session.profile_of("home"), None);
            assert_eq!(session.dns.mode_in_use(), GLOBAL);
        }
    }
}

/// Whoever has set it. It need not even have an effect: here, the global mode is the same.
#[tokio::test]
async fn saved_defaults_replace_any_mode_on_a_link_that_networkd_does_not_manage() {
    let mut session = at_home(unmanaged(), None).await;
    someone_sets(&session.private, "yes").await;
    save_and_keep(&mut session, DEFAULTS).await;
    assert_eq!(session.dns.mode_in_use(), GLOBAL);

    let setup = Setup {
        global_mode: "yes",
        ..unmanaged()
    };
    let mut session = at_home(setup, None).await;
    save_and_keep(&mut session, STRICT).await;
    session.restart();
    save_and_keep(&mut session, DEFAULTS).await;
    assert_eq!(session.dns.calls().len(), 2);
}

/// networkd has managed the link when the profile was kept, but no longer does. The profile would be
/// back if it does that again.
#[tokio::test]
async fn saved_defaults_also_remove_a_profile_that_networkd_does_not_use_any_more() {
    let mut session = at_home(Setup::default(), Script::default()).await;
    save_and_keep(&mut session, STRICT).await;
    session.dns.change(|setup| setup.managed = false);
    save_until_asked(&mut session, DEFAULTS).await;
    let failed = Reply::Fails("No space left");
    session.helper().change(|script| script.remove = failed);
    answer(&mut session, KeyCode::Char('y')).await;
    let left = "Error: Default settings kept, but an old profile is still there: No space left. \
                Wi-Fi home";
    assert_eq!(session.status(), (left, true));
    assert_eq!(session.profile_of("home"), Some(STRICT.profile()));

    // The next time, netui tries again.
    session.helper().change(|now| *now = Script::default());
    save_and_keep(&mut session, DEFAULTS).await;
    let removed = "Wi-Fi home, the default settings kept on wlan3, old profile removed";
    assert_eq!(session.status(), (removed, false));
    assert_eq!(session.profile_of("home"), None);
    assert_eq!(
        session.helper().calls().last().unwrap(),
        "Remove wlan3 home"
    );
}

/// netui would go back to DoT off for `eduroam` otherwise.
#[tokio::test]
async fn eduroam_keeps_the_defaults_that_were_chosen_for_it() {
    let networks = vec![network("eduroam", "psk", -4000).connected()];
    let mut session = Session::with_networks(Setup::default(), Script::default(), networks).await;
    session.save("eduroam", STRICT);
    session.until_asked().await;
    answer(&mut session, KeyCode::Char('y')).await;
    session.save("eduroam", DEFAULTS);
    session.until_asked().await;
    answer(&mut session, KeyCode::Char('y')).await;
    assert_eq!(session.profile_of("eduroam"), None);

    session.netui.app.begin_config_edit().expect("a row");
    let shown = session
        .netui
        .app
        .edit_config()
        .profile()
        .expect("a profile");
    assert_eq!(shown, Profile::default());
    session.press(KeyCode::Esc);
    session.disconnect("eduroam").await;
    let calls = session.helper().calls().len();
    session.connect("eduroam").await;
    assert_eq!(session.status(), ("Connected to eduroam", false));
    assert_eq!(session.helper().calls().len(), calls);
}

/// The removal is right then, but not that the network is connected with other settings.
#[tokio::test]
async fn after_the_removal_netui_looks_whether_the_network_is_still_connected() {
    for is_connecting in [true, false] {
        for change in [
            None,
            Some((Reply::Fails("No space left"), Polkit::Allows)),
            Some((Reply::Works, Polkit::Waits)),
        ] {
            let mut session = at_home(Setup::default(), Script::default()).await;
            save_and_keep(&mut session, STRICT).await;
            if is_connecting {
                session.disconnect("home").await;
                session.refresh().await;
                session.save("home", DEFAULTS);
                session.connect_until_asked("home").await;
            } else {
                save_until_asked(&mut session, DEFAULTS).await;
            }
            let status = match change {
                None => format!("Error: Profile removed, but {LOST}. Wi-Fi home"),
                Some((_, Polkit::Allows)) => "Error: Default settings kept, but the empty profile \
                                              still applies: No space left. Wi-Fi home"
                    .into(),
                Some(_) => "Error: Default settings kept. Not confirmed that the profile was \
                            removed: timed out: netui-helper did not answer. Wi-Fi home"
                    .into(),
            };
            if let Some((remove, polkit)) = change {
                session.helper().change(|script| {
                    script.remove = remove;
                    script.polkit = polkit;
                });
            }
            if matches!(change, Some((_, Polkit::Waits))) {
                // While someone could type the password.
                session.press(KeyCode::Char('y'));
                soon("polkit asks", || session.helper().is_asking()).await;
                iwd_joins(&session, "cafe").await;
                session.until_action_ends().await;
            } else {
                iwd_joins(&session, "cafe").await;
                session.press(KeyCode::Char('y'));
                session.until_action_ends().await;
            }

            assert_eq!(session.status(), (status.as_str(), true));
            assert_eq!(session.profile_of("home").is_some(), change.is_some());
        }
    }

    // It is not certain that it has left.
    let mut session = at_home(Setup::default(), Script::default()).await;
    save_and_keep(&mut session, STRICT).await;
    session.disconnect("home").await;
    session.refresh().await;
    session.save("home", DEFAULTS);
    session.connect_until_asked("home").await;
    session.iwd.silence("Connected");
    answer(&mut session, KeyCode::Char('y')).await;
    let unknown = "Error: Profile removed, but not confirmed that the network is still connected: \
                   timed out: iwd did not answer. Wi-Fi home";
    assert_eq!(session.status(), (unknown, true));

    // While the helper removes it, also if it is an old one that does not apply.
    for is_managed in [true, false] {
        let mut session = at_home(Setup::default(), Script::default()).await;
        save_and_keep(&mut session, STRICT).await;
        session.dns.change(|setup| setup.managed = is_managed);
        save_until_asked(&mut session, DEFAULTS).await;
        session
            .helper()
            .change(|script| script.remove_delay = Duration::from_millis(500));
        session.press(KeyCode::Char('y'));
        session
            .apply_until(|event| {
                matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("Removing"))
            })
            .await;
        iwd_joins(&session, "cafe").await;
        until_action_ends(&mut session).await;
        let status = format!("Error: Profile removed, but {LOST}. Wi-Fi home");
        assert_eq!(session.status(), (status.as_str(), true));
        assert_eq!(session.profile_of("home"), None);
    }
    // An old one cannot be removed.
    let mut session = at_home(Setup::default(), Script::default()).await;
    save_and_keep(&mut session, STRICT).await;
    session.disconnect("home").await;
    session.refresh().await;
    session.dns.change(|setup| setup.managed = false);
    session.save("home", DEFAULTS);
    session.connect_until_asked("home").await;
    session.helper().change(|script| {
        script.remove = Reply::Fails("No space left");
        script.remove_delay = Duration::from_millis(500);
    });
    session.press(KeyCode::Char('y'));
    session
        .apply_until(|event| {
            matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("Removing"))
        })
        .await;
    iwd_joins(&session, "cafe").await;
    session.until_action_ends().await;
    let left = "Error: Default settings kept, but an old profile is still there: No space left. \
                Wi-Fi home";
    assert_eq!(session.status(), (left, true));
}

/// Nobody should have to type a password for nothing.
#[tokio::test]
async fn saved_defaults_change_nothing_if_there_is_no_profile() {
    let without_resolved = Setup {
        resolved_runs: false,
        ..unmanaged()
    };
    for setup in [Setup::default(), unmanaged(), without_resolved] {
        let mut session = at_home(setup, Script::default()).await;

        save(&mut session, DEFAULTS).await;

        let nothing = "Nothing to change, home has no profile";
        assert_eq!(session.status(), (nothing, false));
        assert_eq!(session.helper().calls(), [""; 0]);
        assert_eq!(session.dns.calls(), [""; 0]);
    }
}

/// netui only lists the networks of wpa_supplicant.
#[tokio::test]
async fn a_network_of_wpa_supplicant_gets_no_profile() {
    let bus = PrivateBus::start();
    let home = Bss {
        ssid: b"home",
        signal: -40,
        key_mgmt: &["wpa-psk"],
    };
    let _mock = MockWpaSupplicant::start(&bus, vec![(vec![home], Vec::new())]).await;
    let mut netui = Netui::new(bus.bus(TIMEOUTS));
    let mut networks = listed(&netui.actions.bus).await;
    networks[0].connected = true;
    list_networks(&mut netui.app, networks);

    netui.app.begin_config_edit().expect("a row");
    netui.app.cycle_edit_dot_mode(false);
    netui.handle_terminal_event(Event::Key(KeyEvent::from(KeyCode::Enter)));
    while netui.app.is_busy() {
        let event = netui.recv_backend_event().await.expect("an event");
        netui.apply_backend_event(event);
    }

    let refused = "Error: Profile of home not applied: backend operation is not available: netui \
                   needs iwd for the profiles of networks, and this one is connected through \
                   wpa_supplicant. Wi-Fi home";
    assert_eq!(netui.app.status_message(), refused);
    assert_eq!(netui.app.input_mode(), &InputMode::Normal);
}
