//! The status line, the busy flag and the messages behind them.

use std::{
    thread::sleep,
    time::{Duration, Instant},
};

use crossterm::event::KeyCode;
use netui_helper::Profile;

use super::{Harness, connected, ethernet, known, open, secured};
use crate::{
    app::{NEWS_DURATION, SelectedNetworkAction},
    event::{BackendEvent, Source},
    model::Ipv4Method,
    secret::Secret,
};

fn status(harness: &Harness) -> (&str, bool) {
    (harness.app.status_message(), harness.app.status_is_error())
}

fn failed(source: Source, error: &str) -> BackendEvent {
    BackendEvent::Failed {
        source,
        error: error.into(),
    }
}

fn logs(harness: &Harness) -> Vec<&str> {
    harness.app.logs().collect()
}

#[test]
fn starts_by_waiting_for_the_backends() {
    let harness = Harness::new();

    assert_eq!(status(&harness), ("Waiting for backend updates", false));
    assert!(!harness.app.is_busy());
}

#[test]
fn a_finished_action_reports_its_result() {
    let mut harness = Harness::new();

    harness.apply(BackendEvent::ActionCompleted(Err("refused".into())));
    assert_eq!(status(&harness), ("Error: refused", true));

    harness.apply(BackendEvent::ActionCompleted(
        Ok("Connected to home".into()),
    ));
    assert_eq!(status(&harness), ("Connected to home", false));
}

#[test]
fn a_backend_error_is_shown_as_an_error() {
    let mut harness = Harness::new();

    harness.apply(failed(Source::Networkd, "bus gone"));

    assert_eq!(status(&harness), ("Error: bus gone", true));
    assert_eq!(logs(&harness), ["[networkd] Error: bus gone"]);
}

#[test]
fn busy_lasts_as_long_as_the_action_whatever_the_scan_does() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::WifiScanStateChanged(true));
    assert!(!harness.app.is_busy());

    assert!(harness.app.begin_backend_action().is_some());
    harness.apply(BackendEvent::WifiScanStateChanged(false));
    assert!(harness.app.is_busy());
    assert!(harness.app.begin_backend_action().is_none());

    harness.apply(BackendEvent::WifiScanStateChanged(true));
    harness.apply(BackendEvent::ActionCompleted(Ok("done".into())));
    assert!(shows_scan(&harness).1);
    assert!(!harness.app.is_busy());
}

#[test]
fn wifi_turning_off_ends_a_scan_but_not_an_action() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::WifiScanStateChanged(true));
    harness.apply(BackendEvent::WifiTurnedOff);
    assert!(!shows_scan(&harness).1);

    assert!(harness.app.begin_backend_action().is_some());
    harness.apply(BackendEvent::WifiTurnedOff);
    assert!(harness.app.is_busy());
}

#[test]
fn the_waiting_text_goes_once_any_backend_reports() {
    let reports: [(BackendEvent, &str); 3] = [
        (BackendEvent::InterfacesUpdated(Vec::new()), "Ready"),
        (
            BackendEvent::WifiNetworksUpdated {
                networks: Vec::new(),
                actions_seen: 0,
            },
            "Ready",
        ),
        (BackendEvent::WifiTurnedOff, "Wi-Fi turned off"),
    ];

    for (report, shown) in reports {
        let mut harness = Harness::new();
        harness.apply(report);
        assert_eq!(status(&harness), (shown, false));
    }
}

#[test]
fn an_error_goes_when_its_own_source_works_again() {
    let mut harness = Harness::new();
    harness.apply(failed(Source::Wifi, "the bus did not answer"));
    harness.apply(failed(Source::Networkd, "networkd went away"));

    harness.interfaces(vec![ethernet("eth0")]);
    assert_eq!(status(&harness), ("Error: the bus did not answer", true));

    harness.networks(vec![secured("home", 80)]);
    assert_eq!(status(&harness), ("Ready", false));
    assert_eq!(
        logs(&harness),
        [
            "[Wi-Fi] Error: the bus did not answer",
            "[networkd] Error: networkd went away",
            "[networkd] working again",
            "[Wi-Fi] working again",
        ]
    );
}

#[test]
fn a_list_leaves_a_failed_scan_request_standing() {
    let mut harness = Harness::new();
    harness.apply(failed(Source::WifiScan, "scan refused"));

    harness.networks(vec![secured("home", 80)]);
    assert_eq!(status(&harness), ("Error: scan refused", true));

    harness.apply(BackendEvent::Recovered(Source::WifiScan));
    assert_eq!(status(&harness), ("Ready", false));
}

#[test]
fn a_repeating_error_is_logged_once_and_does_not_hide_an_action_result() {
    let mut harness = Harness::new();
    harness.apply(failed(Source::Networkd, "networkd is unavailable"));
    harness.apply(BackendEvent::ActionCompleted(
        Ok("Connected to home".into()),
    ));

    for _ in 0..3 {
        harness.apply(failed(Source::Networkd, "networkd is unavailable"));
    }

    assert_eq!(status(&harness), ("Connected to home", false));
    assert_eq!(
        logs(&harness),
        [
            "[networkd] Error: networkd is unavailable",
            "Connected to home",
        ]
    );

    // Another error of the same source is news.
    harness.apply(failed(Source::Networkd, "access denied"));
    assert_eq!(status(&harness), ("Error: access denied", true));

    // Once it is over, what it covered is back.
    harness.interfaces(Vec::new());
    assert_eq!(status(&harness), ("Connected to home", false));
}

#[test]
fn wifi_turned_off_leaves_errors_from_elsewhere() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::ActionCompleted(Err("forget failed".into())));

    harness.apply(BackendEvent::WifiTurnedOff);
    harness.apply(BackendEvent::WifiTurnedOff);
    assert_eq!(status(&harness), ("Error: forget failed", true));

    harness.apply(failed(Source::Networkd, "networkd went away"));
    harness.apply(BackendEvent::WifiTurnedOff);
    assert_eq!(status(&harness), ("Error: networkd went away", true));
}

#[test]
fn wifi_turning_off_is_reported_once_each_time() {
    let mut harness = Harness::new();
    harness.apply(failed(Source::WifiScan, "scan refused"));
    harness.apply(BackendEvent::ActionCompleted(
        Ok("Connected to home".into()),
    ));

    harness.apply(BackendEvent::WifiTurnedOff);
    // The result is out of date, and so is the error about scanning.
    assert_eq!(status(&harness), ("Wi-Fi turned off", false));
    harness.press(KeyCode::Char('6'));
    harness.apply(BackendEvent::WifiTurnedOff);
    assert_eq!(status(&harness), ("IPv6 display: enabled", false));

    harness.networks(Vec::new());
    harness.apply(BackendEvent::WifiTurnedOff);

    assert_eq!(
        logs(&harness),
        [
            "[Wi-Fi scan] Error: scan refused",
            "Connected to home",
            "[Wi-Fi scan] working again",
            "[Wi-Fi] turned off",
            "[Wi-Fi] turned on",
            "[Wi-Fi] turned off",
        ]
    );
}

/// Not the same as Wi-Fi that is turned off (A3).
#[test]
fn a_service_that_stopped_is_an_error_until_there_is_a_list_again() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    let stopped = || BackendEvent::WifiServiceLeft {
        stopped: Some("iwd"),
    };
    harness.apply(failed(Source::WifiScan, "scan refused"));
    harness.apply(BackendEvent::WifiScanStateChanged(true));

    harness.apply(stopped());
    assert_eq!(status(&harness), ("Error: iwd is not running", true));
    assert!(harness.app.wifi_networks().is_empty());
    assert!(!shows_scan(&harness).1);

    harness.networks(vec![known("home", 80)]);
    assert_eq!(status(&harness), ("Ready", false));

    // It stops while there is no adapter, and starts again with one.
    harness.apply(BackendEvent::WifiTurnedOff);
    harness.apply(stopped());
    assert_eq!(status(&harness), ("Error: iwd is not running", true));
    harness.networks(Vec::new());

    assert_eq!(
        logs(&harness),
        [
            "[Wi-Fi scan] Error: scan refused",
            "[Wi-Fi] Error: iwd is not running",
            "[Wi-Fi] working again",
            "[Wi-Fi] turned off",
            "[Wi-Fi] Error: iwd is not running",
            "[Wi-Fi] working again",
        ]
    );
}

#[test]
fn another_service_replaces_the_list_without_an_error() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.apply(BackendEvent::WifiScanStateChanged(true));

    harness.apply(BackendEvent::WifiServiceLeft { stopped: None });

    assert_eq!(status(&harness), ("Ready", false));
    assert!(harness.app.wifi_networks().is_empty());
    assert!(!shows_scan(&harness).1);
}

#[test]
fn a_key_press_takes_the_status_line_from_an_error() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.apply(failed(Source::Networkd, "networkd went away"));

    harness.press(KeyCode::Char('6'));

    assert_eq!(status(&harness), ("IPv6 display: enabled", false));
}

/// Whether the footer shows the scan now, and whether it does once no message is new any more.
fn shows_scan(harness: &Harness) -> (bool, bool) {
    let now = Instant::now();
    (
        harness.app.shows_scan(now),
        harness.app.shows_scan(now + NEWS_DURATION),
    )
}

#[test]
fn a_scan_is_shown_if_there_is_nothing_else_to_say() {
    let mut harness = Harness::new();
    assert_eq!(shows_scan(&harness), (false, false));

    harness.apply(BackendEvent::WifiScanStateChanged(true));
    assert_eq!(shows_scan(&harness), (true, true));

    harness.networks(vec![known("home", 80)]);
    assert_eq!(shows_scan(&harness), (true, true));

    harness.apply(BackendEvent::WifiScanStateChanged(false));
    assert_eq!(shows_scan(&harness), (false, false));
}

#[test]
fn a_message_hides_a_scan_only_while_it_is_new() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.apply(BackendEvent::WifiScanStateChanged(true));

    harness.press(KeyCode::Char('6'));
    assert_eq!(shows_scan(&harness), (false, true));

    // The dialog itself still says what it asks.
    harness.press(KeyCode::Char('d'));
    assert_eq!(status(&harness), ("Forget home?", false));
    assert_eq!(shows_scan(&harness), (false, true));

    harness.apply(BackendEvent::WifiScanStateChanged(false));
    assert_eq!(status(&harness), ("Forget home?", false));
    assert_eq!(shows_scan(&harness), (false, false));
}

#[test]
fn a_running_action_hides_a_scan_until_its_result_is_old() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.apply(BackendEvent::WifiScanStateChanged(true));

    harness.press(KeyCode::Enter);
    assert_eq!(status(&harness), ("Connecting to home...", false));
    assert_eq!(shows_scan(&harness), (false, false));

    harness.apply(BackendEvent::ActionCompleted(Err("refused".into())));
    assert_eq!(status(&harness), ("Error: refused", true));
    assert_eq!(shows_scan(&harness), (false, true));
}

#[test]
fn an_error_is_shown_during_a_scan_and_again_after_it() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::WifiScanStateChanged(true));

    harness.apply(failed(Source::Networkd, "networkd went away"));
    let appeared = Instant::now();
    assert_eq!(shows_scan(&harness), (false, true));

    // Repeating does not make it new, or the scan would never be shown.
    sleep(Duration::from_millis(2));
    harness.apply(failed(Source::Networkd, "networkd went away"));
    assert!(harness.app.shows_scan(appeared + NEWS_DURATION));

    harness.apply(BackendEvent::WifiScanStateChanged(false));
    assert_eq!(status(&harness), ("Error: networkd went away", true));
    assert_eq!(shows_scan(&harness), (false, false));
}

#[test]
fn a_log_message_leaves_the_status_line_alone() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::ActionCompleted(
        Ok("Connected to home".into()),
    ));

    harness.apply(BackendEvent::Log(
        "[DNS] DoT policy could not be applied".into(),
    ));

    assert_eq!(status(&harness), ("Connected to home", false));
    assert_eq!(
        logs(&harness),
        ["Connected to home", "[DNS] DoT policy could not be applied"]
    );
}

#[test]
fn the_log_drops_its_oldest_entries() {
    let mut harness = Harness::new();
    for entry in 0..250 {
        harness.apply(BackendEvent::Log(entry.to_string()));
    }

    let logs = logs(&harness);
    assert_eq!(logs.len(), 200);
    assert_eq!((logs[0], logs[199]), ("50", "249"));
}

#[test]
fn debug_output_of_a_connect_action_does_not_contain_the_password() {
    let action = SelectedNetworkAction::Connect {
        network: secured("home", 80),
        password: Some("hunter2".into()),
    };

    let shown = format!("{action:?}");
    assert!(shown.contains("password: Some(Secret(..))"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
}

#[test]
fn the_selected_action_carries_the_chosen_network() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);

    assert_eq!(
        harness.app.toggle_selected_network(),
        Some(SelectedNetworkAction::Connect {
            network: known("home", 80),
            password: None,
        })
    );
}

#[test]
fn actions_carry_the_raw_ssid() {
    const RAW: &str = "a\u{1b}[2J\n\u{202e}b";

    let mut saved = Harness::with_networks(vec![known(RAW, 80)]);
    assert_eq!(
        saved.app.toggle_selected_network(),
        Some(SelectedNetworkAction::Connect {
            network: known(RAW, 80),
            password: None,
        })
    );
    saved.app.forget_selected_network();
    assert_eq!(
        saved.app.submit_confirmation(),
        Some(SelectedNetworkAction::Forget {
            network: known(RAW, 80)
        })
    );

    let mut online = Harness::with_networks(vec![connected(RAW, 80)]);
    assert_eq!(online.app.toggle_selected_network(), None);
    assert_eq!(
        online.app.submit_confirmation(),
        Some(SelectedNetworkAction::Disconnect {
            network: connected(RAW, 80)
        })
    );

    let mut unknown = Harness::with_networks(vec![secured(RAW, 80)]);
    assert_eq!(unknown.app.toggle_selected_network(), None);
    assert_eq!(
        unknown.app.submit_password(),
        Some((secured(RAW, 80), Secret::default()))
    );
}

#[test]
fn profiles_of_names_that_look_the_same_stay_separate() {
    let mut harness = Harness::with_networks(vec![known("a\u{1}", 80), known("a\u{2}", 60)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Right);
    harness.press(KeyCode::Down);
    harness.type_text("192.0.2.10/24");
    harness.press(KeyCode::Down);
    harness.type_text("192.0.2.1");
    harness.press(KeyCode::Enter);

    assert_eq!(
        harness.app.wifi_config(&known("a\u{1}", 80)).ipv4_method,
        Ipv4Method::Static
    );
    assert_eq!(
        harness.app.wifi_config(&known("a\u{2}", 80)).ipv4_method,
        Ipv4Method::Dhcp
    );
}

#[test]
fn a_password_goes_to_the_network_it_was_asked_for() {
    let mut harness = Harness::with_networks(vec![open("Cafe", 60), secured("Cafe", 80)]);
    harness.press(KeyCode::Enter);
    harness.type_text("secret");

    // The open one is now the stronger one, and takes the selected row.
    harness.networks(vec![open("Cafe", 100), secured("Cafe", 80)]);

    assert_eq!(
        harness.app.submit_password(),
        Some((secured("Cafe", 80), "secret".into()))
    );
}

/// networkd cannot tell them apart. See `AUDIT.md`, "Matching and precedence".
#[test]
fn networks_with_one_name_share_the_profile_of_their_adapter() {
    let mut harness = Harness::with_networks(vec![open("Cafe", 60), secured("Cafe", 80)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text("192.0.2.53");
    harness.press(KeyCode::Enter);

    let dns = |network| harness.app.wifi_config(&network).dns_servers;
    assert_eq!(dns(secured("Cafe", 80)), "192.0.2.53");
    assert_eq!(dns(open("Cafe", 60)), "192.0.2.53");

    let mut elsewhere = secured("Cafe", 80);
    elsewhere.objects.interface = "wlan1".into();
    let wanted = harness.app.wanted_profile(&elsewhere).expect("a profile");
    assert_eq!(wanted.profile, Profile::default());
    // The user has not asked for that, so netui says it.
    assert_eq!(wanted.elsewhere.as_deref(), Some("wlan0"));
    assert_eq!(dns(elsewhere), "");
}
