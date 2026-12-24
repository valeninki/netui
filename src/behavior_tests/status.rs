//! The status line, the busy flag and the messages behind them.

use crossterm::event::KeyCode;

use super::{Harness, connected, ethernet, known, open, secured};
use crate::{
    app::{BackendEvent, SelectedNetworkAction},
    backend::{BackendError, Ipv4Method},
    dns_error_message,
};

fn status(harness: &Harness) -> (&str, bool) {
    (harness.app.status_message(), harness.app.status_is_error())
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

    harness.apply(BackendEvent::Error("bus gone".into()));

    assert_eq!(status(&harness), ("Error: bus gone", true));
}

#[test]
fn busy_lasts_until_both_the_scan_and_the_action_end() {
    let mut harness = Harness::new();
    assert!(harness.app.begin_backend_action().is_some());
    harness.apply(BackendEvent::WifiScanStateChanged(true));

    harness.apply(BackendEvent::ActionCompleted(Ok("done".into())));
    assert!(harness.app.is_busy());

    harness.apply(BackendEvent::WifiScanStateChanged(false));
    assert!(!harness.app.is_busy());
}

#[test]
fn wifi_turning_off_ends_a_scan_but_not_an_action() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::WifiScanStateChanged(true));
    harness.apply(BackendEvent::WifiTurnedOff);
    assert!(!harness.app.wifi_scanning());
    assert!(!harness.app.is_busy());

    assert!(harness.app.begin_backend_action().is_some());
    harness.apply(BackendEvent::WifiTurnedOff);
    assert!(harness.app.is_busy());
}

#[test]
fn b6_an_error_stays_after_the_backend_recovers() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::Error("networkd went away".into()));

    harness.interfaces(vec![ethernet("eth0")]);
    harness.networks(vec![secured("home", 80)]);

    assert_eq!(status(&harness), ("Error: networkd went away", true));
}

#[test]
fn b6_wifi_turned_off_clears_an_error_from_somewhere_else() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::ActionCompleted(Err("forget failed".into())));

    harness.apply(BackendEvent::WifiTurnedOff);

    assert_eq!(status(&harness), ("Wi-Fi turned off", false));
}

#[test]
fn b6_a_repeating_backend_error_hides_an_action_result() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::ActionCompleted(
        Ok("Connected to home".into()),
    ));

    harness.apply(BackendEvent::Error("networkd is unavailable".into()));

    assert_eq!(status(&harness), ("Error: networkd is unavailable", true));
}

#[test]
fn b6_log_messages_never_reach_the_status_line() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::ActionCompleted(
        Ok("Connected to home".into()),
    ));

    harness.apply(BackendEvent::Log(
        "[DNS] DoT policy could not be applied".into(),
    ));

    assert_eq!(status(&harness), ("Connected to home", false));
}

#[test]
fn s3_a_dns_error_loses_its_detail() {
    let message = dns_error_message(BackendError::Operation(
        "org.freedesktop.resolve1.LinkBusy: Link eth0 is managed".into(),
    ));

    assert_eq!(message, "[DNS] DoT policy could not be applied");
}

#[test]
fn s5_debug_output_of_a_connect_action_contains_the_password() {
    let action = SelectedNetworkAction::Connect {
        network: secured("home", 80),
        password: "hunter2".into(),
    };

    assert!(format!("{action:?}").contains("hunter2"));
}

#[test]
fn the_selected_action_carries_the_chosen_network() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);

    assert_eq!(
        harness.app.toggle_selected_network(),
        Some(SelectedNetworkAction::Connect {
            network: known("home", 80),
            password: String::new(),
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
            password: String::new(),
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
        Some((secured(RAW, 80), String::new()))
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

#[test]
fn profiles_of_networks_with_one_name_stay_separate() {
    let mut harness = Harness::with_networks(vec![open("Cafe", 60), secured("Cafe", 80)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text("192.0.2.53");
    harness.press(KeyCode::Enter);

    let dns = |network| harness.app.wifi_config(&network).dns_servers;
    assert_eq!(dns(secured("Cafe", 80)), "192.0.2.53");
    assert_eq!(dns(open("Cafe", 60)), "");
}
