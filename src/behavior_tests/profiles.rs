//! Applying a profile, checking it, and keeping or undoing it. Everything runs on a private
//! bus. What netui says must match what the mocks use, see [`Session::until_action_ends`].

use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use netui_helper::{Profile, own_file::Directories, service};

use super::{
    mock_bus::{
        PrivateBus,
        dns::{OTHER_SERVER, OWN_FILE, PROFILE_SERVER, Polkit, Setup},
        helper::{Reply, Script},
        iwd::{Radio, network, network_path},
        wpa_supplicant::{Bss, MockWpaSupplicant},
    },
    session::{DEFAULTS, EVERYTHING, STRICT, Session, Settings, TIMEOUTS, soon},
};
use crate::{
    Netui,
    app::InputMode,
    backend::{
        BackendError, DnsOverTlsMode,
        bus::Cancel,
        helper::{Client, Trial},
    },
    event::BackendEvent,
};

const APPLY: &str = "Apply home, connected to nothing";
const KEPT: &str =
    "Connected to home, 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict kept on wlan3";
const REMOVED: &str =
    "Connected to home, profile removed, /etc/systemd/network/20-wifi.network applies on wlan3";
const DEAD_GATEWAY: &str = "192.0.2.254";

const ADDRESS: Settings = Settings {
    address: EVERYTHING.address,
    ..DEFAULTS
};

/// The other settings are those of [`EVERYTHING`].
const WITH_DEAD_GATEWAY: Settings = Settings {
    address: Some(("192.0.2.10/24", DEAD_GATEWAY)),
    ..EVERYTHING
};

async fn with_everything(script: impl Into<Option<Script>>) -> Session {
    Session::with_home(Setup::default(), script, EVERYTHING).await
}

fn has_joined_home(session: &Session) -> bool {
    let connect = format!("Connect {}", network_path(3, "home", "psk"));
    session.iwd.calls().contains(&connect)
}

// ---------------------------------------------------------------------------
// Keeping
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_profile_is_in_use_before_joining_and_stays_after_a_y() {
    let mut session = with_everything(Script::default()).await;

    let question = session.connect_until_asked("home").await;

    // Already then, so that the first DNS query is encrypted.
    assert_eq!(session.helper().calls(), [APPLY]);
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    assert!(session.helper().has_trial());
    assert_eq!(
        question.settings,
        "192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict"
    );
    assert_eq!(question.interface, "wlan3");
    assert!(question.doubts.is_empty());

    session.press(KeyCode::Char('y'));
    // Not yet: the helper has not answered.
    assert_eq!(session.status(), ("Keeping the profile...", false));
    session.until_action_ends().await;

    assert_eq!(session.status(), (KEPT, false));
    assert_eq!(session.last_log(), KEPT);
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
}

#[tokio::test]
async fn a_kept_profile_is_neither_applied_nor_asked_about_again() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;

    session.connect("home").await;

    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
    let in_use = KEPT.replace("kept", "in use");
    assert_eq!(session.status(), (in_use.as_str(), false));

    // Saving the same again changes nothing.
    session.save("home", EVERYTHING);
    session.connect("home").await;
    assert_eq!(session.helper().calls().len(), 2);
}

#[tokio::test]
async fn every_change_is_asked_about_also_going_back_to_the_defaults() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;

    for settings in [ADDRESS, DEFAULTS] {
        session.disconnect("home").await;
        session.save("home", settings);
        session.connect_and_keep("home").await;
        // The defaults need none.
        let profile = Some(settings.profile()).filter(|profile| *profile != Profile::default());
        assert_eq!(session.profile_of("home"), profile);
        assert!(!session.netui.app.status_is_error());
    }
    assert_eq!(session.status(), (REMOVED, false));
    assert_eq!(
        session.helper().calls().last().unwrap(),
        "Remove wlan3 home"
    );

    // Now there is nothing left to do.
    session.disconnect("home").await;
    let calls = session.helper().calls().len();
    session.connect("home").await;
    assert_eq!(session.status(), ("Connected to home", false));
    assert_eq!(session.helper().calls().len(), calls);
}

/// Networks have to share a link without sharing a profile.
#[tokio::test]
async fn a_profile_is_only_for_its_own_network() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;

    session.connect("cafe").await;

    assert_eq!(session.status(), ("Connected to cafe", false));
    assert_eq!(session.profile_of("cafe"), None);
}

#[tokio::test]
async fn the_question_can_be_answered_during_a_scan() {
    let mut session = with_everything(Script::default()).await;
    session.connect_until_asked("home").await;
    session
        .netui
        .apply_backend_event(BackendEvent::WifiScanStateChanged(true));

    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;

    assert_eq!(session.status(), (KEPT, false));
}

#[tokio::test]
async fn the_question_replaces_an_open_log() {
    let mut session = with_everything(Script::default()).await;
    session.start_connection("home");
    session.press(KeyCode::Char('l'));

    session.until_asked().await;
}

// ---------------------------------------------------------------------------
// Undoing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn without_a_y_in_time_the_profile_is_undone() {
    let mut session = with_everything(Script::default()).await;
    session.connect_until_asked("home").await;
    let asked = Instant::now();

    // Enter starts a connection, so a held key must not answer the question.
    for key in [KeyCode::Enter, KeyCode::Char(' '), KeyCode::Char('q')] {
        session.press(key);
    }
    assert!(matches!(
        session.netui.app.input_mode(),
        InputMode::Keep { .. }
    ));
    session.until_action_ends().await;

    assert!(asked.elapsed() > TIMEOUTS.keep - Duration::from_millis(100));
    assert_eq!(session.profile_of("home"), None);
    assert_eq!(session.helper().calls(), [APPLY, "Revert"]);
    let shown = "Error: Profile undone, nobody kept it within 1 s. Connected to home";
    assert_eq!(session.status(), (shown, true));
    // An answer that comes too late does nothing.
    session.press(KeyCode::Char('y'));
    assert_eq!(session.status(), (shown, true));
}

/// The key is pressed before netui hears that the time is over.
#[tokio::test]
async fn a_y_that_comes_too_late_is_not_reported_as_kept() {
    let mut session = with_everything(Script::default()).await;
    session.connect_until_asked("home").await;
    // The screen does not hear about it meanwhile.
    soon("the profile is undone", || !session.helper().has_trial()).await;

    session.press(KeyCode::Char('y'));
    assert_eq!(session.status(), ("Keeping the profile...", false));
    session.until_action_ends().await;

    assert!(
        session
            .netui
            .app
            .status_message()
            .contains("Profile undone")
    );
    assert!(session.netui.app.status_is_error());
}

#[tokio::test]
async fn n_and_escape_undo_the_profile_at_once() {
    for key in [KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Esc] {
        let mut session = with_everything(Script::default()).await;
        session.connect_until_asked("home").await;

        session.press(key);
        session.until_action_ends().await;

        assert_eq!(session.profile_of("home"), None);
        assert_eq!(
            session.status(),
            ("Profile undone. Connected to home", false)
        );
        assert!(!session.netui.app.should_quit());

        // It was not kept, so it is asked about again.
        session.connect("cafe").await;
        session.connect_and_keep("home").await;
    }
}

#[tokio::test]
async fn undoing_a_change_brings_back_the_profile_that_was_kept() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.save("home", ADDRESS);

    session.connect_until_asked("home").await;
    assert_eq!(session.profile_of("home"), Some(ADDRESS.profile()));
    session.press(KeyCode::Char('n'));
    session.until_action_ends().await;

    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    // netui knows that this one is in use.
    session.disconnect("home").await;
    session.save("home", EVERYTHING);
    session.connect("home").await;
    assert!(!session.netui.app.status_is_error());
}

#[tokio::test]
async fn a_problem_with_undoing_is_an_error() {
    const LEFT: &str = "The previous settings of wlan3 are back, but DNS queries may stay \
                        unencrypted: polkit";
    let cases = [
        (
            Reply::Fails(LEFT),
            format!("Problem with undoing the profile: {LEFT}"),
        ),
        (
            Reply::Stopping,
            "Not confirmed that the profile was undone: netui-helper is stopping".into(),
        ),
        (
            Reply::Crashes,
            "Not confirmed that the profile was undone: netui-helper ended without an answer"
                .into(),
        ),
        (
            Reply::WorksSilently,
            "Not confirmed that the profile was undone: timed out: netui-helper did not answer"
                .into(),
        ),
    ];

    for (revert, problem) in cases {
        let mut session = with_everything(Script {
            revert,
            ..Script::default()
        })
        .await;
        session.connect_until_asked("home").await;
        session.press(KeyCode::Char('n'));
        session.until_action_ends().await;

        let shown = format!("Error: {problem}. Connected to home");
        assert_eq!(session.status(), (shown.as_str(), true));
        // Because netui has left the bus.
        assert_eq!(session.profile_of("home"), None);
    }
}

/// How a profile can stay in use although netui wants to undo it, or has to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Left {
    AfterAnswer(char),
    /// The helper fails while it applies the profile, and cannot take that back.
    WhileApplying,
    WhileAuthorizing,
    WhileJoining,
    /// Applied after joining, because of the user's own files.
    AfterJoining {
        can_disconnect: bool,
    },
}

/// Strict stays in use for `home`, although the default settings were kept before.
async fn with_leftover(left: Left) -> Session {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.save("home", DEFAULTS);
    session.connect_and_keep("home").await;
    session.disconnect("home").await;

    let reply = Reply::Fails("No space left");
    session.helper().change(|script| {
        script.cannot_undo = true;
        script.revert = reply;
        script.keep = reply;
        script.apply = match left {
            Left::WhileApplying | Left::AfterJoining { .. } => reply,
            Left::WhileAuthorizing => Reply::WorksSilently,
            _ => Reply::Works,
        };
    });
    if let Left::AfterJoining { can_disconnect } = left {
        let text = "[Match]\nSSID=home\n";
        session.private.write("etc/20-home.network", text);
        if !can_disconnect {
            session.iwd.silence("Disconnect");
        }
    }
    session.save("home", STRICT);
    match left {
        Left::AfterAnswer(key) => {
            session.connect_until_asked("home").await;
            session.press(KeyCode::Char(key));
        }
        Left::WhileJoining => {
            session.iwd.set_radio(Radio {
                joining: Duration::from_secs(60),
                ..Radio::default()
            });
            session.start_connection("home");
            let is_joining = || session.iwd.station_state(3) == "connecting";
            soon("iwd joins", is_joining).await;
            session.press(KeyCode::Esc);
        }
        _ => session.start_connection("home"),
    }
    session.until_action_ends().await;

    let (status, is_error) = session.status();
    assert!(is_error && status.contains("No space left"), "{status}");
    assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
    session.iwd.set_radio(Radio::default());
    session.helper().change(|now| *now = Script::default());
    session
}

/// The check alone would not notice what is left, because it looks only at what the default
/// settings set.
#[tokio::test]
async fn after_a_problem_with_undoing_the_defaults_are_applied_again() {
    for left in [
        Left::AfterAnswer('n'),
        Left::AfterAnswer('y'),
        Left::WhileApplying,
        Left::WhileAuthorizing,
        Left::WhileJoining,
        Left::AfterJoining {
            can_disconnect: true,
        },
        Left::AfterJoining {
            can_disconnect: false,
        },
    ] {
        let mut session = with_leftover(left).await;

        session.save("home", DEFAULTS);
        session.start_connection("home");
        session
            .apply_until(|event| {
                assert!(
                    !matches!(event, BackendEvent::ActionCompleted(_)),
                    "{left:?}: {event:?}"
                );
                matches!(event, BackendEvent::KeepProfile { .. })
            })
            .await;
        session.press(KeyCode::Char('y'));
        session.until_action_ends().await;

        assert_eq!(session.profile_of("home"), None);
        assert_eq!(session.dns.mode_in_use(), "opportunistic");
        assert!(!session.netui.app.status_is_error());
    }
}

/// Nothing is left then, so nobody is asked again.
#[tokio::test]
async fn after_a_change_that_was_certainly_undone_the_kept_profile_is_still_known() {
    let refused = Script {
        polkit: Polkit::Denies,
        ..Script::default()
    };
    let stopping = Script {
        stopping: 3,
        ..Script::default()
    };
    // What the user presses, and whether netui is still joining by then.
    for (script, key) in [
        (Script::default(), Some((KeyCode::Char('n'), false))),
        (Script::default(), Some((KeyCode::Esc, true))),
        (refused, None),
        (stopping, None),
    ] {
        let mut session = with_everything(Script::default()).await;
        session.connect_and_keep("home").await;
        session.disconnect("home").await;
        session.helper().change(|now| *now = script);
        session.save("home", STRICT);
        match key {
            Some((key, true)) => {
                session.iwd.set_radio(Radio {
                    joining: Duration::from_secs(60),
                    ..Radio::default()
                });
                session.start_connection("home");
                let is_joining = || session.iwd.station_state(3) == "connecting";
                soon("iwd joins", is_joining).await;
                session.press(key);
            }
            Some((key, false)) => {
                session.connect_until_asked("home").await;
                session.press(key);
            }
            None => session.start_connection("home"),
        }
        session.until_action_ends().await;
        session.iwd.set_radio(Radio::default());
        session.helper().change(|now| *now = Script::default());

        session.save("home", EVERYTHING);
        session.connect("home").await;

        let in_use = KEPT.replace("kept", "in use");
        assert_eq!(session.status(), (in_use.as_str(), false));
    }
}

#[tokio::test]
async fn the_profile_is_undone_if_netui_vanishes() {
    // Its task ends, and with it the connection, as when the process ends.
    let mut session = with_everything(Script::default()).await;
    session.connect_until_asked("home").await;
    let adapter = session.network("home").objects.adapter;
    assert!(session.netui.actions.end_adapter_task(&adapter));
    soon("the helper undoes it", || !session.helper().has_trial()).await;
    assert_eq!(session.profile_of("home"), None);
    // Nobody has said so.
    assert_eq!(session.helper().calls(), [APPLY]);

    // Quitting while the question is open.
    let mut session = with_everything(Script::default()).await;
    session.connect_until_asked("home").await;
    let control_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    session.netui.handle_terminal_event(Event::Key(control_c));
    assert!(session.netui.app.should_quit());
    session.netui = Netui::new(session.netui.actions.bus.clone());
    soon("the helper undoes it", || !session.helper().has_trial()).await;
    assert_eq!(session.profile_of("home"), None);
}

#[tokio::test]
async fn a_failed_or_canceled_connection_undoes_the_profile() {
    let mut session = with_everything(Script::default()).await;
    session.iwd.lose(&network_path(3, "home", "psk"));
    session.connect("home").await;
    assert_eq!(session.helper().calls(), [APPLY, "Revert"]);
    assert_eq!(session.profile_of("home"), None);
    assert!(session.netui.app.status_is_error());
    assert!(!session.netui.app.status_message().contains("Connected"));

    let mut session = with_everything(Script::default()).await;
    session.iwd.set_radio(Radio {
        joining: Duration::from_secs(60),
        ..Radio::default()
    });
    session.start_connection("home");
    let connect = format!("Connect {}", network_path(3, "home", "psk"));
    session.iwd.received(&connect).await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    assert_eq!(session.status(), ("Connection to home canceled", false));
    assert_eq!(session.helper().calls(), [APPLY, "Revert"]);
    assert_eq!(session.profile_of("home"), None);
}

#[tokio::test]
async fn canceling_the_check_undoes_the_profile() {
    let mut session = Session::with_home(
        Setup {
            address_state: "configuring",
            ..Setup::default()
        },
        Script::default(),
        EVERYTHING,
    )
    .await;
    session.start_connection("home");
    session
        .apply_until(|event| {
            matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("Checking"))
        })
        .await;
    // Neither in use nor kept, and nothing says so.
    let checking = "Checking the profile. Connected to home";
    assert_eq!(session.status(), (checking, false));

    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    assert_eq!(
        session.status(),
        ("Profile undone. Connected to home", false)
    );
    assert_eq!(session.profile_of("home"), None);
}

/// Nothing is on trial then, and it stays the one that was kept.
#[tokio::test]
async fn canceling_the_check_of_a_kept_profile_changes_nothing() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session
        .dns
        .change(|setup| setup.address_state = "configuring");

    session.start_connection("home");
    session
        .apply_until(|event| {
            matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("Checking"))
        })
        .await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    let stopped = "Error: Stopped checking the profile. Connected to home";
    assert_eq!(session.status(), (stopped, true));
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));

    session
        .dns
        .change(|setup| setup.address_state = "configured");
    session.disconnect("home").await;
    session.connect("home").await;
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
}

// ---------------------------------------------------------------------------
// Not applied
// ---------------------------------------------------------------------------

/// A network with Strict would otherwise run without it.
#[tokio::test]
async fn netui_does_not_connect_without_the_profile_of_the_user() {
    let polkit = |polkit| {
        Some(Script {
            polkit,
            ..Script::default()
        })
    };
    let apply = |apply| {
        Some(Script {
            apply,
            ..Script::default()
        })
    };
    let cases = [
        (None, "netui-helper is not installed"),
        (
            polkit(Polkit::Denies),
            "Not authorized: polkit does not allow it",
        ),
        (
            polkit(Polkit::HasNoAgent),
            "authorization needed, but no polkit agent is running",
        ),
        (
            polkit(Polkit::Waits),
            "timed out: netui-helper did not answer",
        ),
        (
            apply(Reply::Fails(
                "Another change has not been kept or undone yet",
            )),
            "Another change has not been kept or undone yet",
        ),
        // It was applied, but netui cannot know.
        (
            apply(Reply::WorksSilently),
            "timed out: netui-helper did not answer",
        ),
    ];

    for (script, reason) in cases {
        let is_installed = script.is_some();
        let mut session = with_everything(script).await;

        session.connect("home").await;

        let shown = format!("Error: Profile not applied: {reason}. Not connected");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.last_log(), shown);
        assert!(!has_joined_home(&session), "{reason}");
        assert!(!session.is_connected());
        assert_eq!(session.profile_of("home"), None);
        // Nobody can allow it later either.
        assert!(!is_installed || !session.helper().is_asking());
        for entry in session.netui.app.logs() {
            assert!(!entry.contains("Connected"), "{entry}");
        }
        let footer = session.footer(80);
        assert!(footer.contains("Profile not applied"), "{footer}");
    }
}

/// Also with a profile, which is looked at before the network is joined.
#[tokio::test]
async fn a_profile_is_not_tried_for_a_row_of_iwd_once_only_wpa_supplicant_runs() {
    let session = with_everything(Script::default()).await;
    let home = session.network("home");
    let Session {
        mut netui,
        iwd,
        private,
        ..
    } = session;
    iwd.stop().await;
    let bss = Bss {
        ssid: b"home",
        signal: -40,
        key_mgmt: &["wpa-psk"],
    };
    let _wpa_supplicant = MockWpaSupplicant::start(&private, vec![(vec![bss], vec![])]).await;

    let effect = netui.app.connect(home, None);
    netui.run(effect);
    loop {
        let event = tokio::time::timeout(TIMEOUTS.join, netui.recv_backend_event());
        let event = event.await.expect("the action ends").expect("event");
        let is_done = matches!(event, BackendEvent::ActionCompleted(_));
        netui.apply_backend_event(event);
        if is_done {
            break;
        }
    }

    let shown = "Error: Not connected: backend operation is not available: this network was \
                 listed by iwd, but netui uses wpa_supplicant now";
    assert_eq!(netui.app.status_message(), shown);
}

/// The next helper undoes it, but netui cannot see that.
#[tokio::test]
async fn a_helper_that_crashes_leaves_netui_in_doubt() {
    let mut session = with_everything(Script {
        apply: Reply::Crashes,
        ..Script::default()
    })
    .await;

    session.connect("home").await;

    let shown = "Error: Profile not applied: netui-helper ended without an answer. Problem with \
                 undoing the profile: There is no change of yours to keep or undo. Not connected";
    assert_eq!(session.status(), (shown, true));
    assert!(!has_joined_home(&session));
}

#[tokio::test]
async fn escape_takes_back_the_question_for_a_password() {
    let mut session = with_everything(Script {
        polkit: Polkit::Waits,
        ..Script::default()
    })
    .await;
    session.start_connection("home");
    soon("polkit asks", || session.helper().is_asking()).await;

    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    assert!(!session.helper().is_asking());
    assert_eq!(session.status(), ("Connection to home canceled", false));
    assert!(!has_joined_home(&session));
}

/// The user has not asked for this profile, so it is no reason to stay offline.
#[tokio::test]
async fn eduroam_works_without_the_helper_but_netui_says_what_is_missing() {
    let mut session = Session::start(Setup::default(), None).await;
    session.connect("eduroam").await;
    assert!(session.is_connected());
    let shown = "Error: Profile not applied: netui-helper is not installed. Connected to eduroam";
    assert_eq!(session.status(), (shown, true));

    let mut session = Session::start(Setup::default(), Script::default()).await;
    let question = session.connect_and_keep("eduroam").await;
    assert_eq!(question.settings, "DoT off");
    assert_eq!(session.dns.mode_in_use(), "no");
}

/// As it is in practice: 802.1X, and set up in iwd.
#[tokio::test]
async fn b11_eduroam_with_802_1x_is_joined_with_the_mode_that_netui_chooses_for_it() {
    let networks = vec![network("eduroam", "8021x", -4000).known()];
    let mut session = Session::with_networks(Setup::default(), Script::default(), networks).await;

    let question = session.connect_and_keep("eduroam").await;

    assert_eq!(question.settings, "DoT off");
    let shown = "Connected to eduroam, DoT off kept on wlan3";
    assert_eq!(session.status(), (shown, false));
    assert!(session.is_connected());
    assert!(session.iwd.passphrases().is_empty());
}

#[tokio::test]
async fn eduroam_works_even_if_networkd_hangs() {
    let setup = Setup {
        networkd_runs: false,
        ..Setup::default()
    };
    let mut session = Session::start(setup, Script::default()).await;
    let _networkd = session
        .private
        .serve_silence("org.freedesktop.network1")
        .await;

    session.connect("eduroam").await;
    assert!(session.is_connected());
    let shown = "Error: Profile not applied: timed out: systemd-networkd did not answer. \
                 Connected to eduroam";
    assert_eq!(session.status(), (shown, true));

    // What the user has asked for is something else.
    session.save("home", STRICT);
    session.connect("home").await;
    let shown = "Error: Not connected: timed out: systemd-networkd did not answer";
    assert_eq!(session.status(), (shown, true));
    assert!(!has_joined_home(&session));
}

/// Other networks do not need it.
#[tokio::test]
async fn without_a_profile_netui_works_without_the_helper() {
    let mut session = Session::start(Setup::default(), None).await;

    session.connect("home").await;
    assert_eq!(session.status(), ("Connected to home", false));
    session.save("home", DEFAULTS);
    session.disconnect("home").await;
    session.connect("home").await;

    assert_eq!(session.status(), ("Connected to home", false));
}

// ---------------------------------------------------------------------------
// What an earlier netui has kept
// ---------------------------------------------------------------------------

const OFF: Settings = Settings {
    dns_over_tls: DnsOverTlsMode::Off,
    ..DEFAULTS
};

fn unmanaged() -> Setup {
    Setup {
        managed: false,
        ..Setup::default()
    }
}

#[tokio::test]
async fn saved_defaults_replace_what_was_kept_before_a_restart() {
    for (setup, settings, mode) in [
        (Setup::default(), EVERYTHING, "yes"),
        (unmanaged(), OFF, "no"),
    ] {
        let is_managed = setup.managed;
        let mut session = Session::with_home(setup, Script::default(), settings).await;
        session.connect_and_keep("home").await;
        session.disconnect("home").await;
        session.restart();
        session.save("home", DEFAULTS);

        // It is a change like any other, so it can be undone.
        let question = session.connect_until_asked("home").await;
        assert_eq!(question.settings, "the default settings");
        assert_eq!(session.dns.mode_in_use(), "opportunistic");
        session.press(KeyCode::Char('n'));
        session.until_action_ends().await;
        assert!(!session.netui.app.status_is_error());
        let is_back = || session.dns.mode_in_use() == mode;
        soon("the kept mode is back", is_back).await;

        session.disconnect("home").await;
        session.connect_and_keep("home").await;
        let kept = "Connected to home, the default settings kept on wlan3";
        let status = if is_managed { REMOVED } else { kept };
        assert_eq!(session.status(), (status, false));
        assert_eq!(session.dns.mode_in_use(), "opportunistic");
        assert_eq!(session.profile_of("home"), None);

        // From now on, there is nothing left to do.
        session.disconnect("home").await;
        let calls = (session.helper().calls().len(), session.dns.calls().len());
        session.connect("home").await;
        assert_eq!(session.status(), ("Connected to home", false));
        let now = (session.helper().calls().len(), session.dns.calls().len());
        assert_eq!(now, calls);
    }
}

/// Nobody should have to type a password for nothing.
#[tokio::test]
async fn saved_defaults_change_nothing_if_nothing_was_kept() {
    for setup in [
        Setup::default(),
        unmanaged(),
        Setup {
            networkd_runs: false,
            ..unmanaged()
        },
        Setup {
            resolved_runs: false,
            ..unmanaged()
        },
    ] {
        let mut session = Session::with_home(setup, Script::default(), OFF).await;
        session.save("home", DEFAULTS);

        session.connect("home").await;

        assert_eq!(session.status(), ("Connected to home", false));
        assert!(session.helper().calls().is_empty());
        assert!(session.dns.calls().is_empty());
    }

    // The profile of another network stays as it is.
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.restart();
    session.save("cafe", DEFAULTS);
    session.connect("cafe").await;
    assert_eq!(session.status(), ("Connected to cafe", false));
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
}

/// Otherwise netui would connect with the settings that the user no longer wants.
#[tokio::test]
async fn netui_says_so_if_it_cannot_replace_what_was_kept() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.restart();
    session.save("home", DEFAULTS);
    session
        .helper()
        .change(|script| script.polkit = Polkit::Denies);
    session.connect("home").await;
    let shown = "Error: Profile not applied: Not authorized: polkit does not allow it. Not \
                 connected";
    assert_eq!(session.status(), (shown, true));

    // netui cannot even tell whether there is something.
    let setup = Setup {
        networkd_runs: false,
        ..Setup::default()
    };
    let mut session = Session::with_home(setup, Script::default(), DEFAULTS).await;
    let _networkd = session
        .private
        .serve_silence("org.freedesktop.network1")
        .await;
    session.connect("home").await;
    let shown = "Error: Not confirmed that the default settings are in use: timed out: \
                 systemd-networkd did not answer. Connected to home";
    assert_eq!(session.status(), (shown, true));
}

// ---------------------------------------------------------------------------
// A helper that is stopping
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_next_helper_is_asked_if_one_is_stopping() {
    let mut session = with_everything(Script {
        stopping: 2,
        ..Script::default()
    })
    .await;

    session.connect_and_keep("home").await;

    assert_eq!(session.helper().calls(), [APPLY, APPLY, APPLY, "Keep"]);
    assert_eq!(session.status(), (KEPT, false));
    let retries: Vec<_> = session
        .netui
        .app
        .logs()
        .filter(|entry| entry.contains("trying again"))
        .collect();
    assert_eq!(
        retries,
        [
            "[Profile] netui-helper was stopping, trying again (2 of 3)",
            "[Profile] netui-helper was stopping, trying again (3 of 3)",
        ]
    );
}

#[tokio::test]
async fn netui_gives_up_if_every_helper_is_stopping() {
    let mut session = with_everything(Script {
        stopping: usize::MAX,
        ..Script::default()
    })
    .await;

    session.connect("home").await;

    assert_eq!(session.helper().calls(), [APPLY; 3]);
    let shown = "Error: Profile not applied: netui-helper is stopping. Not connected";
    assert_eq!(session.status(), (shown, true));
    assert!(!has_joined_home(&session));
}

/// The text is for people. Only the name of the error counts.
#[tokio::test]
async fn an_error_with_the_same_text_is_not_tried_again() {
    let mut session = with_everything(Script {
        apply: Reply::Fails("The helper is stopping. Try again"),
        ..Script::default()
    })
    .await;

    session.connect("home").await;

    assert_eq!(session.helper().calls(), [APPLY]);
}

// ---------------------------------------------------------------------------
// Not kept
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_a_confirmed_answer_counts_as_kept() {
    let cases = [
        (
            Reply::Fails("No space left"),
            "Profile not kept: No space left",
        ),
        (
            Reply::Stopping,
            "Profile not kept: netui-helper is stopping",
        ),
        (
            Reply::Crashes,
            "Not confirmed that the profile was kept: netui-helper ended without an answer",
        ),
        (
            Reply::WorksSilently,
            "Not confirmed that the profile was kept: timed out: netui-helper did not answer",
        ),
    ];

    for (keep, reason) in cases {
        let mut session = with_everything(Script {
            keep,
            ..Script::default()
        })
        .await;

        session.connect_and_keep("home").await;

        let shown = format!("Error: {reason}. Connected to home");
        assert_eq!(session.status(), (shown.as_str(), true));
        for entry in session.netui.app.logs() {
            assert!(!entry.contains("kept on"), "{entry}");
        }
        // It is not sent again, because the next helper knows nothing about it.
        assert_eq!(session.helper().calls(), [APPLY, "Keep"]);

        // netui does not rely on it later.
        session.helper().change(|script| script.keep = Reply::Works);
        session.disconnect("home").await;
        session.connect_and_keep("home").await;
        assert_eq!(session.status(), (KEPT, false));
    }
}

/// Without knowing what the helper has, going back to the defaults is a change as well.
#[tokio::test]
async fn an_unconfirmed_profile_can_still_be_taken_back() {
    let mut session = with_everything(Script {
        keep: Reply::WorksSilently,
        ..Script::default()
    })
    .await;
    session.connect_and_keep("home").await;
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    session.helper().change(|script| script.keep = Reply::Works);
    session.disconnect("home").await;
    session.save("home", DEFAULTS);

    session.connect_and_keep("home").await;

    assert_eq!(session.profile_of("home"), None);
}

#[tokio::test]
async fn a_trial_that_the_helper_has_ended_is_not_kept() {
    let mut session = with_everything(Script::default()).await;
    session.connect_until_asked("home").await;
    session.helper().end_trial();

    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;

    let shown = "Error: Profile not kept: There is no change of yours to keep or undo. \
                 Connected to home";
    assert_eq!(session.status(), (shown, true));
}

// ---------------------------------------------------------------------------
// The check
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_question_says_that_the_gateway_does_not_answer() {
    let mut session =
        Session::with_home(Setup::default(), Script::default(), WITH_DEAD_GATEWAY).await;

    let question = session.connect_until_asked("home").await;
    assert_eq!(question.doubts, ["Gateway 192.0.2.254 does not answer"]);
    let screen = session.screen(100, 24);
    for text in [
        "Keep 192.0.2.10/24 via 192.0.2.254, DNS 9.9.9.9, DoT strict on wlan3?",
        "Gateway 192.0.2.254 does not answer",
        "Undone in 1 s",
        "[y] Keep  [n/Esc] Undo",
        "Network: \"home\"",
    ] {
        assert!(screen.contains(text), "{text}\n{screen}");
    }
    // What matters is visible on a small terminal, too.
    let screen = session.screen(50, 10);
    assert!(screen.contains("Undone in 1 s"), "{screen}");

    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;
    let shown = "Error: Gateway 192.0.2.254 does not answer. Connected to home, profile kept";
    assert_eq!(session.status(), (shown, true));
}

/// It may only be away for a moment, so nothing is undone.
#[tokio::test]
async fn a_kept_gateway_that_stops_answering_is_reported() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.private.set_reachable(&[]);

    session.connect("home").await;

    let shown = "Error: Gateway 192.0.2.1 does not answer. Connected to home, profile in use";
    assert_eq!(session.status(), (shown, true));
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
}

/// The helper's answer is not enough.
#[tokio::test]
async fn a_profile_that_is_not_in_use_is_undone_without_asking() {
    let default = Setup::default;
    let cases = [
        (
            Setup {
                earlier_file: Some("/etc/systemd/network/00-lan.network"),
                ..default()
            },
            EVERYTHING,
            "systemd-networkd uses /etc/systemd/network/00-lan.network instead",
        ),
        (
            Setup {
                address_state: "configuring",
                ..default()
            },
            EVERYTHING,
            "systemd-networkd has not set 192.0.2.10/24",
        ),
        (
            Setup {
                handover: None,
                ..default()
            },
            EVERYTHING,
            "systemd-resolved uses other DNS servers",
        ),
        (
            Setup {
                handover: None,
                ..default()
            },
            STRICT,
            "systemd-resolved uses the mode \"opportunistic\" instead",
        ),
        (
            Setup {
                resolved_runs: false,
                ..default()
            },
            STRICT,
            "systemd-resolved is unavailable",
        ),
    ];

    for (setup, settings, reason) in cases {
        let mut session = Session::with_home(setup, Script::default(), settings).await;

        session.connect("home").await;

        let shown = format!("Error: Profile undone: {reason}. Connected to home");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.helper().calls(), [APPLY, "Revert"]);
        assert_eq!(session.profile_of("home"), None);
    }
}

const REVERT: &str = "To undo that, run: resolvectl revert wlan3";

/// networkd keeps what `resolvectl` sets at run time, and it outranks the profile.
#[tokio::test]
async fn a_setting_of_resolvectl_is_named_as_the_reason() {
    let default = Setup::default;
    let cases = [
        (
            Setup {
                runtime_servers: Some(OTHER_SERVER),
                ..default()
            },
            EVERYTHING,
            format!("wlan3 has other DNS servers, set with resolvectl. {REVERT}"),
        ),
        (
            Setup {
                runtime_mode: Some("opportunistic"),
                ..default()
            },
            STRICT,
            format!("wlan3 has the DoT mode \"opportunistic\", set with resolvectl. {REVERT}"),
        ),
        (
            Setup {
                runtime_servers: Some(OTHER_SERVER),
                runtime_mode: Some("no"),
                ..default()
            },
            EVERYTHING,
            format!(
                "wlan3 has other DNS servers and the DoT mode \"no\", set with resolvectl. \
                 {REVERT}"
            ),
        ),
        // networkd does not say where its settings come from.
        (
            Setup {
                runtime_servers: Some(OTHER_SERVER),
                says_sources: false,
                ..default()
            },
            EVERYTHING,
            "systemd-resolved uses other DNS servers".into(),
        ),
        (
            Setup {
                runtime_mode: Some("opportunistic"),
                says_sources: false,
                ..default()
            },
            STRICT,
            "systemd-resolved uses the mode \"opportunistic\" instead".into(),
        ),
    ];

    for (setup, settings, reason) in cases {
        let mut session = Session::with_home(setup, Script::default(), settings).await;

        session.connect("home").await;

        let shown = format!("Error: Profile undone: {reason}. Connected to home");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.helper().calls(), [APPLY, "Revert"]);
        assert_eq!(session.profile_of("home"), None);
    }
}

/// A setting that agrees with the profile, or that the profile leaves alone, is no reason.
#[tokio::test]
async fn a_setting_of_resolvectl_that_does_not_contradict_the_profile_is_no_reason() {
    let servers = Settings {
        dns_over_tls: DnsOverTlsMode::Default,
        ..EVERYTHING
    };
    let cases = [
        // The same values.
        (
            Setup {
                runtime_servers: Some(PROFILE_SERVER),
                runtime_mode: Some("yes"),
                ..Setup::default()
            },
            EVERYTHING,
        ),
        // The profile leaves them to the files.
        (
            Setup {
                runtime_servers: Some(OTHER_SERVER),
                ..Setup::default()
            },
            STRICT,
        ),
        (
            Setup {
                runtime_mode: Some("no"),
                ..Setup::default()
            },
            servers,
        ),
    ];

    for (setup, settings) in cases {
        let mut session = Session::with_home(setup, Script::default(), settings).await;

        let question = session.connect_until_asked("home").await;

        assert_eq!(question.doubts, Vec::<String>::new());
        session.press(KeyCode::Char('y'));
        session.until_action_ends().await;
        assert!(
            !session.netui.app.status_is_error(),
            "{:?}",
            session.status()
        );
        assert_eq!(session.profile_of("home"), Some(settings.profile()));
    }
}

#[tokio::test]
async fn a_kept_profile_that_is_no_longer_in_use_is_applied_again() {
    let mut session = with_everything(Script::default()).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session
        .dns
        .change(|setup| setup.earlier_file = Some(OWN_FILE));

    session.connect("home").await;
    let shown = format!(
        "Error: Profile not in use: systemd-networkd uses {OWN_FILE} instead. Connected to home"
    );
    assert_eq!(session.status(), (shown.as_str(), true));

    session.dns.change(|setup| setup.earlier_file = None);
    session.disconnect("home").await;
    session.connect_and_keep("home").await;
    assert_eq!(session.status(), (KEPT, false));
}

// ---------------------------------------------------------------------------
// Who manages the link
// ---------------------------------------------------------------------------

/// Before anyone has to type a password.
#[tokio::test]
async fn an_address_that_iwd_would_set_too_is_refused() {
    let conflict = "iwd sets addresses and DNS servers itself (EnableNetworkConfiguration=true \
                    in its main.conf), so the profile can only change DoT";
    let unknown = "iwd does not say whether it sets addresses itself";
    let servers = Settings {
        dns_servers: "9.9.9.9",
        ..DEFAULTS
    };

    for (enabled, settings, reason) in [
        (Some(true), ADDRESS, conflict),
        (Some(true), servers, conflict),
        (None, ADDRESS, unknown),
    ] {
        let mut session = Session::with_home(Setup::default(), Script::default(), settings).await;
        session.iwd.set_configures_network(enabled);

        session.connect("home").await;

        assert!(
            session
                .netui
                .app
                .status_message()
                .starts_with("Error: Not connected: ")
        );
        assert!(session.netui.app.status_message().ends_with(reason));
        assert!(session.netui.app.status_is_error());
        assert!(session.helper().calls().is_empty());
        assert!(!has_joined_home(&session));
    }

    // DoT is not iwd's business.
    let mut session = Session::with_home(Setup::default(), Script::default(), STRICT).await;
    session.iwd.set_configures_network(Some(true));
    session.connect_and_keep("home").await;
    assert!(!session.netui.app.status_is_error());
}

#[tokio::test]
async fn an_unmanaged_link_gets_no_address_and_no_connection() {
    let default = Setup::default;
    for setup in [
        Setup {
            managed: false,
            ..default()
        },
        Setup {
            networkd_runs: false,
            managed: false,
            ..default()
        },
    ] {
        let mut session = Session::with_home(setup, Script::default(), EVERYTHING).await;

        session.connect("home").await;

        let shown = "Error: Not connected: systemd-networkd does not manage wlan3, so netui \
                     cannot set an address, gateway or DNS servers";
        assert_eq!(session.status(), (shown, true));
        assert!(!has_joined_home(&session));
        assert!(session.helper().calls().is_empty());
        assert!(session.dns.calls().is_empty());
    }
}

/// Only once the link is connected, networkd knows which file it uses.
#[tokio::test]
async fn files_for_certain_networks_make_netui_join_first() {
    const CONNECTED: &str = "Apply home, connected to home";
    let file = |session: &Session| {
        let text = "[Match]\nSSID=home\n";
        session.private.write("etc/20-home.network", text);
    };

    for managed_only_on in [None, Some("home")] {
        let setup = Setup {
            managed_only_on,
            ..Setup::default()
        };
        let mut session = Session::with_home(setup, Script::default(), EVERYTHING).await;
        file(&session);
        session.connect_and_keep("home").await;
        assert_eq!(session.helper().calls(), [CONNECTED, "Keep"]);
        assert_eq!(session.status(), (KEPT, false));
        // Kept, so there is no difference any more.
        session.disconnect("home").await;
        session.connect("home").await;
        assert_eq!(session.helper().calls(), [CONNECTED, "Keep"]);
        assert!(!session.netui.app.status_is_error());
    }

    // The profile cannot be applied, so netui does not stay connected.
    let mut session = with_everything(None).await;
    file(&session);
    session.connect("home").await;
    let shown = "Error: Profile not applied: netui-helper is not installed. Disconnected again";
    assert_eq!(session.status(), (shown, true));
    assert!(has_joined_home(&session));
    assert!(!session.is_connected());

    // It turns out that networkd does not manage the link there.
    let setup = Setup {
        managed_only_on: Some("cafe"),
        ..Setup::default()
    };
    let mut session = Session::with_home(setup.clone(), Script::default(), EVERYTHING).await;
    file(&session);
    session.connect("home").await;
    assert!(
        session
            .netui
            .app
            .status_message()
            .ends_with("Disconnected again")
    );
    assert!(session.netui.app.status_is_error());
    assert!(!session.is_connected());
    assert!(session.helper().calls().is_empty());

    // For DoT alone, resolved is enough.
    let mut session = Session::with_home(setup, Script::default(), STRICT).await;
    file(&session);
    session.connect_and_keep("home").await;
    assert_eq!(session.dns.calls(), [r#"resolved "yes""#]);
    assert!(session.helper().calls().is_empty());
}

#[tokio::test]
async fn netui_says_so_if_it_cannot_leave_the_network_again() {
    let mut session = with_everything(None).await;
    session
        .private
        .write("etc/20-home.network", "[Match]\nSSID=home\n");
    session.iwd.silence("Disconnect");

    session.connect("home").await;

    let (status, is_error) = session.status();
    assert!(is_error);
    assert!(
        status.starts_with(
            "Error: Profile not applied: netui-helper is not installed. Still connected without it"
        ),
        "{status}"
    );
}

// ---------------------------------------------------------------------------
// The real helper
// ---------------------------------------------------------------------------

/// The mock cannot show that netui and the real helper mean the same by a call, or that the
/// helper's error is the one that netui tries again after.
#[tokio::test]
async fn netui_and_the_real_helper_understand_each_other() {
    let private = PrivateBus::start();
    let _polkit = private.serve_silence("org.freedesktop.PolicyKit1").await;
    let bus = private.bus(TIMEOUTS);
    private.write("run/keep", "");
    private.write("etc/keep", "");
    let directories: Directories = bus.network_files();
    let limits = service::Limits {
        answer: Duration::from_millis(200),
        authorize: Duration::from_secs(5),
        ..service::Limits::default()
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (connection, polkit_connection) = (private.connect().await, private.connect().await);
    let helper = tokio::spawn(async move {
        let stopped = async {
            let _ = stopped.await;
        };
        let served = connection.clone();
        let result = service::run(served, polkit_connection, directories, limits, stopped).await;
        service::close(connection, limits).await;
        result
    });

    let (events, mut received) = tokio::sync::mpsc::channel(8);
    let target = crate::model::ConfigTarget::Wifi {
        interface: "wlan3".into(),
        ssid: b"home".to_vec(),
    };
    let link = target.link().expect("a link");
    let owner = zbus::fdo::DBusProxy::new(&private.connect().await)
        .await
        .expect("bus");
    while !owner
        .name_has_owner(service::NAME.try_into().expect("a name"))
        .await
        .expect("an answer")
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Both wait for polkit, so the arguments were accepted.
    let (handle, mut cancel) = Cancel::new();
    let client = Client::open(&bus).await.expect("a connection");
    let remove = client.remove(&bus, &link, &events, &mut cancel);
    let (result, ()) = tokio::join!(remove, async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        handle.cancel();
    });
    assert!(matches!(result, Err(BackendError::Canceled)), "{result:?}");

    // Then the helper is told to stop.
    let mut cancel = Cancel::never();
    let profile = EVERYTHING.profile();
    let apply = Trial::start(&bus, &link, &profile, &events, &mut cancel);
    let (result, ()) = tokio::join!(apply, async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        stop.send(()).expect("a running helper");
    });

    // netui has asked for the next helper. The private bus cannot start one.
    let Err(failure) = result else {
        panic!("nobody has allowed it");
    };
    assert!(
        matches!(failure.reason, BackendError::HelperMissing),
        "{failure:?}"
    );
    let BackendEvent::Log(entry) = received.recv().await.expect("an event") else {
        panic!("not a log entry");
    };
    assert_eq!(
        entry,
        "[Profile] netui-helper was stopping, trying again (2 of 3)"
    );
    helper.await.expect("helper").expect("a clean end");
}

#[tokio::test]
async fn the_mode_of_a_profile_outlives_nothing_that_was_undone() {
    let mut session = Session::with_home(
        Setup::default(),
        Script::default(),
        Settings {
            dns_over_tls: DnsOverTlsMode::Off,
            ..DEFAULTS
        },
    )
    .await;
    session.connect_until_asked("home").await;
    assert_eq!(session.dns.mode_in_use(), "no");
    session.press(KeyCode::Char('n'));
    session.until_action_ends().await;

    assert_eq!(session.dns.mode_in_use(), "opportunistic");
}
