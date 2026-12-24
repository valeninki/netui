//! How the selected rows behave as lists change.

use crossterm::event::KeyCode;

use super::{Harness, connected, ethernet, interface, known, loopback, open, secured};
use crate::{
    app::{BackendEvent, ConfigTarget, InputMode},
    backend::{WifiNetwork, WifiSecurity},
};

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

fn wired(name: &str) -> ConfigTarget {
    ConfigTarget::Ethernet {
        interface: name.into(),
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

#[test]
fn ethernet_rows_alone_start_with_the_first_one_selected() {
    let mut harness = Harness::new();
    harness.interfaces(vec![loopback(), ethernet("eth0"), ethernet("eth1")]);

    assert_eq!(harness.selected_wifi_row(), Some(0));
    assert_eq!(highlighted(&mut harness), wired("eth0"));
}

#[test]
fn ethernet_rows_come_before_wifi_rows() {
    let mut harness = Harness::with_networks(vec![secured("a", 90)]);
    harness.interfaces(vec![loopback(), ethernet("eth0")]);

    assert_eq!(harness.selected_wifi_row(), Some(1));
    assert_eq!(highlighted(&mut harness), wifi("a"));
    harness.press(KeyCode::Up);
    assert_eq!(harness.selected_wifi_row(), Some(0));
    assert_eq!(highlighted(&mut harness), wired("eth0"));
}

#[test]
fn a_signal_change_keeps_the_selected_network() {
    let mut harness = Harness::with_networks(vec![known("a", 90), known("b", 80)]);
    harness.press(KeyCode::Down);
    assert_eq!(harness.selected_wifi_row(), Some(1));

    harness.networks(vec![known("a", 70), known("b", 80)]);

    assert_eq!(harness.selected_wifi_row(), Some(0));
    assert_eq!(highlighted(&mut harness), wifi("b"));
}

#[test]
fn plugging_in_or_unplugging_an_adapter_keeps_the_selected_network() {
    let mut harness = Harness::with_networks(vec![known("a", 90), known("b", 80)]);
    harness.press(KeyCode::Down);

    harness.interfaces(vec![ethernet("usb0")]);
    assert_eq!(harness.selected_wifi_row(), Some(2));
    assert_eq!(highlighted(&mut harness), wifi("b"));

    harness.interfaces(Vec::new());
    assert_eq!(harness.selected_wifi_row(), Some(1));
    assert_eq!(highlighted(&mut harness), wifi("b"));
}

#[test]
fn hotplug_keeps_the_selected_interface_in_both_panes() {
    let mut harness = Harness::new();
    harness.interfaces(vec![loopback(), ethernet("eth1")]);
    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Down);

    harness.interfaces(vec![loopback(), ethernet("eth0"), ethernet("eth1")]);

    assert_eq!(harness.selected_interface_row(), Some(2));
    assert_eq!(highlighted(&mut harness), wired("eth1"));
    harness.press(KeyCode::Tab);
    assert_eq!(harness.selected_wifi_row(), Some(1));
    assert_eq!(highlighted(&mut harness), wired("eth1"));
}

#[test]
fn the_selected_network_may_change_its_objects() {
    let mut harness = Harness::with_networks(vec![secured("a", 90), secured("b", 80)]);
    harness.press(KeyCode::Down);

    // Saved, connected, and now seen best by another adapter.
    let mut b = connected("b", 80);
    b.objects.adapter = super::test_path("adapter", "2");
    b.objects.network = super::test_path("network", "b on adapter 2");
    harness.networks(vec![secured("a", 90), b]);

    assert_eq!(harness.selected_wifi_row(), Some(0));
    assert_eq!(highlighted(&mut harness), wifi("b"));
}

#[test]
fn a_network_with_the_same_name_does_not_take_over_the_selection() {
    let mut harness = Harness::with_networks(vec![secured("Cafe", 80), open("Cafe", 60)]);

    harness.networks(vec![open("Cafe", 100), secured("Cafe", 80)]);
    assert_eq!(highlighted(&mut harness), wifi("Cafe"));

    harness.networks(vec![open("Cafe", 100)]);
    assert_eq!(harness.selected_wifi_row(), None);
}

#[test]
fn names_that_only_look_the_same_do_not_share_the_selection() {
    let lossy = |byte, signal| WifiNetwork {
        ssid_bytes: vec![b'x', byte],
        ..known("x\u{fffd}", signal)
    };
    let mut harness = Harness::with_networks(vec![lossy(0xfe, 90), lossy(0xff, 80)]);
    harness.press(KeyCode::Down);

    harness.networks(vec![lossy(0xfe, 70), lossy(0xff, 80)]);
    assert_eq!(harness.selected_wifi_row(), Some(0));

    harness.networks(vec![lossy(0xfe, 70)]);
    assert_eq!(harness.selected_wifi_row(), None);
}

#[test]
fn a_selection_that_disappears_is_not_passed_on_and_returns_with_its_row() {
    let mut harness = Harness::with_networks(vec![open("a", 90), known("b", 80)]);
    harness.interfaces(vec![loopback(), interface("wg0", &[])]);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Tab);

    harness.networks(vec![open("a", 90)]);
    harness.interfaces(vec![loopback()]);
    assert_eq!(harness.selected_wifi_row(), None);
    assert_eq!(harness.selected_interface_row(), None);
    for code in [KeyCode::Enter, KeyCode::Char('d'), KeyCode::Char('e')] {
        harness.press(code);
        assert_eq!(harness.app.input_mode(), &InputMode::Normal, "{code:?}");
    }
    assert_eq!(harness.spawned(), 0);

    harness.apply(BackendEvent::WifiTurnedOff);
    harness.networks(vec![open("a", 90), known("b", 80)]);
    harness.interfaces(vec![loopback(), interface("wg0", &[])]);
    assert_eq!(highlighted(&mut harness), wifi("b"));
    assert_eq!(harness.selected_interface_row(), Some(1));
}

#[test]
fn an_arrow_key_starts_over_when_the_selected_row_is_gone() {
    for (code, row) in [(KeyCode::Down, 0), (KeyCode::Up, 1)] {
        let mut harness = Harness::with_networks(vec![known("gone", 90)]);
        harness.networks(vec![known("a", 90), known("b", 80)]);
        assert_eq!(harness.selected_wifi_row(), None);

        harness.press(code);

        assert_eq!(harness.selected_wifi_row(), Some(row), "{code:?}");
    }
}
