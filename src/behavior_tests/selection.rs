//! How the selected rows behave as lists change.

use crossterm::event::KeyCode;

use super::{Harness, connected, ethernet, known, loopback, secured};
use crate::{app::ConfigTarget, backend::WifiSecurity};

fn ssids(harness: &Harness) -> Vec<&str> {
    harness
        .app
        .wifi_networks()
        .iter()
        .map(|network| network.ssid.as_str())
        .collect()
}

/// The target that `e` would edit, which shows what the highlighted row is.
fn highlighted(harness: &mut Harness) -> ConfigTarget {
    let target = harness.app.begin_config_edit().expect("a selected row");
    harness.app.cancel_config_edit();
    target
}

fn wifi(ssid: &str) -> ConfigTarget {
    ConfigTarget::Wifi {
        ssid: ssid.into(),
        security: WifiSecurity::WpaPersonal,
    }
}

#[test]
fn networks_sort_by_connection_then_signal_then_name() {
    let harness = Harness::with_networks(vec![
        secured("c", 50),
        secured("weak", 10),
        connected("joined", 20),
        secured("b", 50),
    ]);

    assert_eq!(ssids(&harness), ["joined", "b", "c", "weak"]);
}

#[test]
fn the_first_update_selects_the_first_row() {
    let mut harness = Harness::new();
    assert_eq!(harness.selected_wifi_row(), None);
    assert_eq!(harness.selected_interface_row(), None);

    harness.networks(vec![secured("a", 90)]);
    harness.interfaces(vec![loopback()]);

    assert_eq!(harness.selected_wifi_row(), Some(0));
    assert_eq!(harness.selected_interface_row(), Some(0));
}

#[test]
fn navigation_wraps_in_both_directions() {
    let mut harness = Harness::with_networks(vec![secured("a", 90), secured("b", 80)]);

    harness.press(KeyCode::Up);
    assert_eq!(harness.selected_wifi_row(), Some(1));
    harness.press(KeyCode::Down);
    assert_eq!(harness.selected_wifi_row(), Some(0));
}

// Interface updates never select a row in the left pane, so with no
// Wi-Fi backend `e` does nothing there until an arrow key is pressed.
#[test]
fn b15_ethernet_rows_alone_start_with_nothing_selected() {
    let mut harness = Harness::new();
    harness.interfaces(vec![ethernet("eth0")]);

    harness.press(KeyCode::Char('e'));

    assert_eq!(harness.selected_wifi_row(), None);
    assert!(!harness.app.is_editing_config());
}

#[test]
fn ethernet_rows_come_before_wifi_rows() {
    let mut harness = Harness::with_networks(vec![secured("a", 90)]);
    harness.interfaces(vec![loopback(), ethernet("eth0")]);

    assert_eq!(
        highlighted(&mut harness),
        ConfigTarget::Ethernet {
            interface: "eth0".into()
        }
    );
    harness.press(KeyCode::Down);
    assert_eq!(highlighted(&mut harness), wifi("a"));
}

#[test]
fn a_list_update_clamps_its_own_selection() {
    let mut harness = Harness::with_networks(vec![secured("a", 90), secured("b", 80)]);
    harness.interfaces(vec![loopback(), ethernet("eth0")]);
    harness.press(KeyCode::Up);
    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Up);
    assert_eq!(harness.selected_wifi_row(), Some(2));
    assert_eq!(harness.selected_interface_row(), Some(1));

    harness.networks(vec![secured("a", 90)]);
    assert_eq!(harness.selected_wifi_row(), Some(1));

    harness.interfaces(vec![loopback()]);
    assert_eq!(harness.selected_interface_row(), Some(0));

    harness.interfaces(Vec::new());
    harness.networks(Vec::new());
    assert_eq!(harness.selected_wifi_row(), None);
    assert_eq!(harness.selected_interface_row(), None);
}

#[test]
fn b2_unplugging_an_adapter_can_leave_the_selection_past_the_end() {
    let mut harness = Harness::with_networks(vec![known("a", 90)]);
    harness.interfaces(vec![ethernet("usb0")]);
    harness.press(KeyCode::Down);

    harness.interfaces(Vec::new());
    harness.press(KeyCode::Char('d'));

    assert_eq!(harness.selected_wifi_row(), Some(1));
    assert_eq!(harness.app.status_message(), "No Wi-Fi network selected");
    assert_eq!(harness.spawned(), 0);
}

#[test]
fn b2_a_signal_change_moves_the_selection_to_another_network() {
    let mut harness = Harness::with_networks(vec![known("a", 90), known("b", 80)]);
    harness.press(KeyCode::Down);
    assert_eq!(highlighted(&mut harness), wifi("b"));

    harness.networks(vec![known("a", 70), known("b", 80)]);

    assert_eq!(harness.selected_wifi_row(), Some(1));
    assert_eq!(highlighted(&mut harness), wifi("a"));
}

#[test]
fn b2_d_after_a_refresh_forgets_a_network_that_was_not_chosen() {
    let mut harness = Harness::with_networks(vec![known("a", 90), known("b", 80)]);
    harness.press(KeyCode::Down);

    harness.networks(vec![known("a", 70), known("b", 80)]);
    harness.press(KeyCode::Char('d'));

    assert_eq!(harness.app.status_message(), "Forgetting network a...");
}

#[test]
fn b2_plugging_in_an_adapter_moves_the_selection_to_another_network() {
    let mut harness = Harness::with_networks(vec![known("a", 90), known("b", 80)]);
    harness.press(KeyCode::Down);
    assert_eq!(highlighted(&mut harness), wifi("b"));

    harness.interfaces(vec![ethernet("usb0")]);

    assert_eq!(highlighted(&mut harness), wifi("a"));
}
