//! The question netui asks before it forgets or disconnects a network.

use crossterm::event::KeyCode;

use super::{Harness, connected, ethernet, known, open, secured, test_path};
use crate::{
    app::{ConfirmAction, InputMode},
    event::{BackendEvent, Effect},
    model::WifiNetwork,
};

fn asking(action: ConfirmAction, network: WifiNetwork) -> InputMode {
    InputMode::Confirm { action, network }
}

fn asked_to_forget(network: WifiNetwork) -> Harness {
    let mut harness = Harness::with_networks(vec![network]);
    harness.press(KeyCode::Char('d'));
    assert!(matches!(
        harness.app.input_mode(),
        InputMode::Confirm { .. }
    ));
    harness
}

/// Checks that the question is gone and that a late answer does nothing.
fn assert_canceled(harness: &mut Harness, status: &str) {
    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), status);
    harness.press(KeyCode::Char('y'));
    assert_eq!(harness.effects, []);
}

#[test]
fn d_asks_and_y_forgets() {
    for (d, y) in [('d', 'y'), ('D', 'Y')] {
        let mut harness = Harness::with_networks(vec![known("home", 80)]);

        harness.press(KeyCode::Char(d));
        assert_eq!(
            harness.app.input_mode(),
            &asking(ConfirmAction::Forget, known("home", 80))
        );
        assert_eq!(harness.app.status_message(), "Forget home?");
        assert_eq!(harness.effects, []);

        harness.press(KeyCode::Char(y));
        assert_eq!(harness.app.input_mode(), &InputMode::Normal);
        assert_eq!(harness.app.status_message(), "Forgetting network home...");
        let network = known("home", 80);
        assert_eq!(harness.effects, [Effect::Forget { network }]);
    }
}

#[test]
fn enter_on_the_connected_network_asks_and_y_disconnects() {
    let mut harness = Harness::with_networks(vec![connected("home", 80)]);

    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.input_mode(),
        &asking(ConfirmAction::Disconnect, connected("home", 80))
    );
    assert_eq!(harness.app.status_message(), "Disconnect from home?");
    assert_eq!(harness.effects, []);

    harness.press(KeyCode::Char('y'));
    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), "Disconnecting from home...");
    let network = connected("home", 80);
    assert_eq!(harness.effects, [Effect::Disconnect { network }]);
}

#[test]
fn n_and_escape_cancel_without_quitting() {
    for code in [KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Esc] {
        let mut harness = asked_to_forget(known("home", 80));
        harness.press(code);
        assert!(!harness.quits(), "{code:?}");
        assert_canceled(&mut harness, "Forget canceled");
    }
}

#[test]
fn other_keys_do_not_answer_the_question() {
    let mut harness = asked_to_forget(known("home", 80));

    // Enter and `d` open the question, so holding them down must not answer it.
    for code in [
        KeyCode::Enter,
        KeyCode::Char('d'),
        KeyCode::Char('q'),
        KeyCode::Char(' '),
        KeyCode::Tab,
        KeyCode::Down,
        KeyCode::Backspace,
    ] {
        harness.press(code);
    }

    assert_eq!(
        harness.app.input_mode(),
        &asking(ConfirmAction::Forget, known("home", 80))
    );
    assert!(!harness.quits());
    assert_eq!(harness.effects, []);
}

#[test]
fn the_question_stays_while_only_the_surroundings_change() {
    let mut harness = asked_to_forget(known("home", 80));

    harness.networks(vec![known("new", 100), known("home", 20)]);
    harness.interfaces(vec![ethernet("usb0")]);
    // wpa_supplicant lists another access point of the same network.
    let mut elsewhere = known("home", 60);
    elsewhere.objects.network = test_path("network", "another access point");
    harness.networks(vec![elsewhere, known("new", 100)]);

    harness.press(KeyCode::Char('y'));
    assert_eq!(harness.app.status_message(), "Forgetting network home...");
    // As it was when netui asked.
    let network = known("home", 80);
    assert_eq!(harness.effects, [Effect::Forget { network }]);
}

#[test]
fn a_network_that_disappears_cancels_the_question() {
    // The other network takes its place in the list.
    let mut harness = asked_to_forget(known("home", 80));
    harness.networks(vec![known("work", 80)]);
    assert_canceled(&mut harness, "Forget canceled: home is no longer available");

    // The same name is not enough.
    let mut harness = asked_to_forget(known("home", 80));
    let mut twin = open("home", 80);
    twin.objects.profile = known("home", 80).objects.profile;
    harness.networks(vec![twin]);
    assert_canceled(&mut harness, "Forget canceled: home is no longer available");
}

#[test]
fn a_network_that_changes_cancels_the_forget_question() {
    let mut another_profile = known("home", 80);
    another_profile.objects.profile = Some(test_path("profile", "another"));

    for changed in [secured("home", 80), another_profile, connected("home", 80)] {
        let mut harness = asked_to_forget(known("home", 80));
        harness.networks(vec![changed]);
        assert_canceled(&mut harness, "Forget canceled: home has changed");
    }
}

#[test]
fn a_network_that_changes_cancels_the_disconnect_question() {
    let mut on_another_adapter = connected("home", 80);
    on_another_adapter.objects.adapter = test_path("adapter", "2");

    for changed in [known("home", 80), on_another_adapter] {
        let mut harness = Harness::with_networks(vec![connected("home", 80)]);
        harness.press(KeyCode::Enter);
        harness.networks(vec![changed]);
        assert_canceled(&mut harness, "Disconnect canceled: home has changed");
    }
}

#[test]
fn wifi_turning_off_cancels_the_question() {
    let mut harness = asked_to_forget(known("home", 80));

    harness.apply(BackendEvent::WifiTurnedOff);

    assert_canceled(&mut harness, "Wi-Fi turned off");
}
