//! Key presses through `handle_terminal_event`.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{Harness, connect, connected, ethernet, known, loopback, open, secured};
use crate::{
    app::{ActivePane, ConfigField, InputMode},
    backend::DnsOverTlsMode,
    event::{BackendEvent, Effect},
    model::{ConfigTarget, Ipv4Method, WifiNetwork, WifiSecurity, WifiService},
    secret::Secret,
};

/// Waits for what is on trial.
const QUIT: Effect = Effect::Quit { at_once: false };

/// Nothing typed yet, and not a question of the running action.
fn prompt_for(network: WifiNetwork) -> InputMode {
    InputMode::Input {
        network,
        typed: Secret::default(),
        answer: None,
    }
}

fn editing(harness: &Harness) -> Option<(ConfigTarget, ConfigField)> {
    Some((
        harness.app.edit_target()?.clone(),
        harness.app.edit_field()?,
    ))
}

/// Nothing was asked or started, and the footer and the log say why.
fn assert_refused(harness: &Harness, reason: &str) {
    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), reason);
    assert!(harness.app.status_is_error());
    assert_eq!(harness.app.logs().last(), Some(reason));
    assert_eq!(harness.effects, []);
}

fn wifi_target(ssid: &str) -> ConfigTarget {
    ConfigTarget::Wifi {
        interface: "wlan0".into(),
        ssid: ssid.into(),
    }
}

fn ethernet_target(name: &str) -> ConfigTarget {
    ConfigTarget::Ethernet {
        interface: name.into(),
    }
}

#[test]
fn q_and_escape_quit_from_the_normal_view() {
    for code in [KeyCode::Char('q'), KeyCode::Esc] {
        let mut harness = Harness::new();
        harness.press(code);
        assert_eq!(harness.effects, [QUIT], "{code:?}");
    }
}

#[test]
fn control_c_quits_from_every_mode() {
    for character in ['c', 'C'] {
        let control_c = Event::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::CONTROL,
        ));

        let mut normal = Harness::new();
        normal.event(control_c.clone());
        assert_eq!(normal.effects, [QUIT]);

        let mut prompt = Harness::with_networks(vec![secured("home", 80)]);
        prompt.press(KeyCode::Enter);
        prompt.event(control_c.clone());
        assert_eq!(prompt.effects, [QUIT]);

        let mut editor = Harness::with_networks(vec![secured("home", 80)]);
        editor.press(KeyCode::Char('e'));
        editor.event(control_c);
        assert_eq!(editor.effects, [QUIT]);
    }
}

#[test]
fn only_key_presses_are_handled() {
    let mut harness = Harness::new();

    for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
        harness.event(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            kind,
        )));
    }
    harness.event(Event::Resize(10, 10));

    assert!(!harness.quits());
}

#[test]
fn tab_switches_panes_and_navigation_follows_the_active_pane() {
    let mut harness = Harness::with_networks(vec![secured("a", 90), secured("b", 80)]);
    harness.interfaces(vec![loopback(), ethernet("eth0")]);

    assert_eq!(harness.app.active_pane(), ActivePane::Wifi);
    assert_eq!(harness.selected_wifi_row(), Some(1));
    harness.press(KeyCode::Char('j'));
    assert_eq!(harness.selected_wifi_row(), Some(2));
    assert_eq!(harness.selected_interface_row(), Some(0));

    harness.press(KeyCode::Tab);
    assert_eq!(harness.app.active_pane(), ActivePane::Interfaces);
    harness.press(KeyCode::Down);
    assert_eq!(harness.selected_interface_row(), Some(1));
    assert_eq!(harness.selected_wifi_row(), Some(2));
    harness.press(KeyCode::Char('k'));
    assert_eq!(harness.selected_interface_row(), Some(0));
    harness.press(KeyCode::Up);
    assert_eq!(harness.selected_interface_row(), Some(1));

    harness.press(KeyCode::Tab);
    assert_eq!(harness.app.active_pane(), ActivePane::Wifi);
}

#[test]
fn six_toggles_ipv6_display() {
    let mut harness = Harness::new();

    harness.press(KeyCode::Char('6'));
    assert!(harness.app.show_ipv6());
    assert_eq!(harness.app.status_message(), "IPv6 display: enabled");

    harness.press(KeyCode::Char('6'));
    assert!(!harness.app.show_ipv6());
}

#[test]
fn enter_on_an_unknown_secured_network_asks_for_a_password() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);

    harness.press(KeyCode::Enter);

    assert_eq!(harness.app.input_mode(), &prompt_for(secured("home", 80)));
    assert_eq!(harness.app.status_message(), "Enter password for home");
    assert_eq!(harness.effects, []);
}

#[test]
fn password_prompt_treats_command_keys_as_text() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Enter);

    harness.type_text("qjkde6 E");
    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Backspace);

    assert_eq!(harness.app.input_buffer(), "qjkde6 ");
    assert_eq!(harness.app.active_pane(), ActivePane::Wifi);
    assert!(!harness.quits());
    assert!(!harness.app.show_ipv6());
    assert_eq!(harness.effects, []);
}

#[test]
fn escape_cancels_the_password_prompt_without_quitting() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.type_text("secret");

    harness.press(KeyCode::Esc);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.input_buffer(), "");
    assert_eq!(harness.app.status_message(), "Connection canceled");
    assert!(!harness.quits());
    assert_eq!(harness.effects, []);
}

#[test]
fn enter_in_the_password_prompt_starts_one_connection() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.type_text("secret");

    harness.press(KeyCode::Enter);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.input_buffer(), "");
    assert_eq!(harness.app.status_message(), "Connecting to home...");
    assert!(harness.app.is_busy());
    assert_eq!(
        harness.effects,
        [connect(secured("home", 80), Some("secret"))]
    );
}

/// What was asked or typed stays for when the action has ended.
#[test]
fn a_dialog_stays_open_while_an_action_runs() {
    for (opens, accepts) in [('e', KeyCode::Enter), ('d', KeyCode::Char('y'))] {
        let mut harness = Harness::with_networks(vec![known("home", 80)]);
        harness.press(KeyCode::Char(opens));
        let dialog = format!("{:?}", harness.app.input_mode());
        assert_ne!(harness.app.input_mode(), &InputMode::Normal);
        assert!(harness.app.begin_action());

        harness.press(accepts);

        assert_eq!(format!("{:?}", harness.app.input_mode()), dialog);
        assert_eq!(harness.app.status_message(), "Please wait...");
        assert_eq!(harness.effects, []);
    }
}

/// Only a question of the running action takes the passphrase while it runs.
#[test]
fn enter_in_the_password_prompt_waits_for_a_running_action() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.type_text("secret");
    assert!(harness.app.begin_action());

    harness.press(KeyCode::Enter);

    assert!(matches!(harness.app.input_mode(), InputMode::Input { .. }));
    assert_eq!(harness.app.input_buffer(), "secret");
    assert_eq!(harness.app.status_message(), "Please wait...");
    assert!(!harness.app.action_asks_for_password());
    assert_eq!(harness.effects, []);
}

#[test]
fn an_empty_password_is_submitted_as_is() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Enter);

    harness.press(KeyCode::Enter);

    assert_eq!(harness.app.status_message(), "Connecting to home...");
    assert_eq!(harness.effects, [connect(secured("home", 80), Some(""))]);
}

#[test]
fn enter_on_an_open_network_connects_at_once() {
    let mut harness = Harness::with_networks(vec![open("cafe", 80)]);

    harness.press(KeyCode::Enter);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), "Connecting to cafe...");
    assert_eq!(harness.effects, [connect(open("cafe", 80), None)]);
}

#[test]
fn a_known_network_is_tried_with_its_saved_password_first() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);

    harness.press(KeyCode::Enter);
    harness.apply(BackendEvent::ActionCompleted(Err("wrong password".into())));
    harness.press(KeyCode::Enter);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), "Connecting to home...");
}

#[test]
fn b11_an_unknown_enterprise_network_is_refused_without_asking_for_a_password() {
    let mut enterprise = secured("campus", 80);
    enterprise.security = WifiSecurity::WpaEnterprise;
    let mut harness = Harness::with_networks(vec![enterprise]);

    harness.press(KeyCode::Enter);

    let shown = "Not supported: 802.1X without a saved profile. iwd needs one for campus";
    assert_refused(&harness, shown);
}

#[test]
fn b11_a_known_enterprise_network_connects_without_asking_for_a_password() {
    let mut enterprise = known("campus", 80);
    enterprise.security = WifiSecurity::WpaEnterprise;
    let mut harness = Harness::with_networks(vec![enterprise.clone()]);

    harness.press(KeyCode::Enter);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), "Connecting to campus...");
    assert_eq!(harness.effects, [connect(enterprise, None)]);
}

#[test]
fn no_network_of_wpa_supplicant_asks_for_a_password_or_connects() {
    for mut network in [open("cafe", 80), secured("home", 80), known("work", 80)] {
        network.objects.service = WifiService::WpaSupplicant;
        let mut harness = Harness::with_networks(vec![network]);

        harness.press(KeyCode::Enter);

        let shown = "Not supported: connecting through wpa_supplicant. netui needs iwd for that";
        assert_refused(&harness, shown);
    }
}

#[test]
fn d_in_the_interfaces_pane_leaves_wifi_networks_alone() {
    let mut harness = Harness::with_networks(vec![known("home", 90), known("work", 80)]);
    harness.interfaces(vec![loopback()]);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Tab);
    assert_eq!(harness.app.active_pane(), ActivePane::Interfaces);

    harness.press(KeyCode::Char('d'));

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(
        harness.app.status_message(),
        "d works only in the Network Connections pane"
    );
    harness.press(KeyCode::Char('y'));
    assert_eq!(harness.effects, []);
}

#[test]
fn d_on_an_unsaved_network_says_that_there_is_nothing_to_forget() {
    let mut harness = Harness::with_networks(vec![secured("cafe", 80)]);

    harness.press(KeyCode::Char('d'));

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), "cafe has no saved profile");
    assert!(!harness.app.status_is_error());
    assert_eq!(harness.effects, []);
}

#[test]
fn d_on_an_ethernet_row_forgets_nothing() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.interfaces(vec![ethernet("eth0")]);
    harness.press(KeyCode::Up);

    harness.press(KeyCode::Char('d'));

    assert_eq!(
        harness.app.status_message(),
        "Ethernet interfaces do not have Wi-Fi profiles to forget"
    );
    assert_eq!(harness.effects, []);
}

#[test]
fn actions_with_nothing_listed_only_report_it() {
    let mut harness = Harness::new();

    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.status_message(),
        "No network connection selected"
    );
    harness.press(KeyCode::Char('d'));
    assert_eq!(harness.app.status_message(), "No Wi-Fi network selected");
    harness.press(KeyCode::Char('e'));
    assert_eq!(
        harness.app.status_message(),
        "Select an Ethernet or Wi-Fi connection first"
    );
    assert_eq!(harness.effects, []);
}

#[test]
fn enter_on_an_ethernet_row_points_to_the_editor() {
    let mut harness = Harness::new();
    harness.interfaces(vec![ethernet("eth0")]);

    harness.press(KeyCode::Enter);

    assert_eq!(
        harness.app.status_message(),
        "Use e to configure the selected Ethernet interface"
    );
    assert_eq!(harness.effects, []);
}

#[test]
fn enter_in_the_interfaces_pane_reports_that_link_control_is_missing() {
    let mut harness = Harness::new();
    harness.interfaces(vec![ethernet("eth0"), loopback()]);
    harness.press(KeyCode::Tab);

    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.status_message(),
        "Wired link control is not available"
    );

    harness.press(KeyCode::Down);
    harness.press(KeyCode::Enter);
    assert_eq!(harness.app.status_message(), "No wired interface selected");
    assert_eq!(harness.effects, []);
}

#[test]
fn e_opens_the_editor_for_the_selected_row() {
    for code in [KeyCode::Char('e'), KeyCode::Char('E')] {
        let mut harness = Harness::with_networks(vec![secured("home", 80)]);
        harness.press(code);
        assert_eq!(
            editing(&harness),
            Some((wifi_target("home"), ConfigField::Method))
        );
        assert_eq!(harness.app.status_message(), "Configure profile for home");
    }

    let mut wifi_pane = Harness::with_networks(vec![secured("home", 80)]);
    wifi_pane.interfaces(vec![ethernet("eth0")]);
    wifi_pane.press(KeyCode::Up);
    wifi_pane.press(KeyCode::Char('e'));
    assert_eq!(
        editing(&wifi_pane),
        Some((ethernet_target("eth0"), ConfigField::Method))
    );

    let mut interface_pane = Harness::new();
    interface_pane.interfaces(vec![loopback(), ethernet("eth0")]);
    interface_pane.press(KeyCode::Tab);
    interface_pane.press(KeyCode::Char('e'));
    assert_eq!(interface_pane.app.input_mode(), &InputMode::Normal);
    assert_eq!(
        interface_pane.app.status_message(),
        "Select an Ethernet or Wi-Fi connection first"
    );
    interface_pane.press(KeyCode::Down);
    interface_pane.press(KeyCode::Char('e'));
    assert_eq!(
        editing(&interface_pane),
        Some((ethernet_target("eth0"), ConfigField::Method))
    );
}

#[test]
fn editor_keys_move_between_fields_and_toggle_choices() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));

    for code in [KeyCode::Left, KeyCode::Right, KeyCode::Char(' ')] {
        let before = harness.app.edit_config().ipv4_method;
        harness.press(code);
        assert_ne!(harness.app.edit_config().ipv4_method, before, "{code:?}");
    }
    assert_eq!(harness.app.edit_config().ipv4_method, Ipv4Method::Static);

    harness.press(KeyCode::Tab);
    assert_eq!(harness.app.edit_field(), Some(ConfigField::IpAddress));
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.edit_field(), Some(ConfigField::Gateway));
    harness.press(KeyCode::BackTab);
    assert_eq!(harness.app.edit_field(), Some(ConfigField::IpAddress));
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.edit_field(), Some(ConfigField::Method));

    harness.press(KeyCode::Up);
    assert_eq!(harness.app.edit_field(), Some(ConfigField::DnsOverTls));
    harness.press(KeyCode::Right);
    assert_eq!(harness.app.edit_config().dns_over_tls, DnsOverTlsMode::Off);
    harness.press(KeyCode::Char(' '));
    assert_eq!(
        harness.app.edit_config().dns_over_tls,
        DnsOverTlsMode::Strict
    );
    harness.press(KeyCode::Left);
    assert_eq!(harness.app.edit_config().dns_over_tls, DnsOverTlsMode::Off);
}

#[test]
fn editor_keys_type_into_text_fields_only() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));

    harness.type_text("qde6");
    assert_eq!(harness.app.edit_config().dns_servers, "");

    harness.press(KeyCode::Down);
    harness.type_text("1.1.1.1x");
    harness.press(KeyCode::Backspace);
    harness.press(KeyCode::Left);

    assert_eq!(harness.app.edit_config().dns_servers, "1.1.1.1");
    assert!(!harness.quits());
    assert!(!harness.app.show_ipv6());
    assert_eq!(harness.effects, []);
}

#[test]
fn enter_saves_the_profile_and_escape_discards_edits() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text("1.1.1.1");

    harness.press(KeyCode::Enter);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    // Nothing was applied yet, and nothing may sound like it.
    assert_eq!(
        harness.app.status_message(),
        "Profile saved, not in use until you connect again"
    );
    assert_eq!(
        harness.app.wifi_config(&secured("home", 80)).dns_servers,
        "1.1.1.1"
    );

    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text(", 9.9.9.9");
    harness.press(KeyCode::Esc);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), "Profile editing canceled");
    assert!(!harness.quits());
    assert_eq!(
        harness.app.wifi_config(&secured("home", 80)).dns_servers,
        "1.1.1.1"
    );
    assert_eq!(harness.effects, []);
}

#[test]
fn an_invalid_profile_keeps_the_editor_open() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text("nope");

    harness.press(KeyCode::Enter);

    assert!(harness.app.is_editing_config());
    assert!(harness.app.status_is_error());
    assert_eq!(
        harness.app.status_message(),
        "Error: DNS server \"nope\" must be valid IPv4"
    );
    assert_eq!(
        harness.app.wifi_config(&secured("home", 80)).dns_servers,
        ""
    );
}

#[test]
fn a_running_action_blocks_further_actions() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);
    assert_eq!(harness.effects, [connect(known("home", 80), None)]);

    for code in [KeyCode::Enter, KeyCode::Char('e'), KeyCode::Char('d')] {
        harness.press(code);
        assert_eq!(harness.app.status_message(), "Please wait...", "{code:?}");
        assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    }
    assert_eq!(harness.effects, [connect(known("home", 80), None)]);

    harness.apply(BackendEvent::ActionCompleted(
        Ok("Connected to home".into()),
    ));
    harness.press(KeyCode::Char('d'));
    harness.press(KeyCode::Char('y'));
    let network = known("home", 80);
    assert_eq!(
        harness.effects,
        [connect(known("home", 80), None), Effect::Forget { network }]
    );
}

#[test]
fn escape_cancels_a_running_action_and_quits_only_after_it() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);

    for _ in 0..2 {
        harness.press(KeyCode::Esc);
        assert!(!harness.quits());
        assert_eq!(harness.app.status_message(), "Canceling...");
    }
    // It has not ended yet, so nothing else can start.
    harness.press(KeyCode::Enter);
    assert_eq!(harness.app.status_message(), "Please wait...");
    assert_eq!(
        harness.effects,
        [connect(known("home", 80), None), Effect::Cancel]
    );

    harness.apply(BackendEvent::ActionCompleted(Ok("canceled".into())));
    harness.press(KeyCode::Esc);
    assert!(harness.quits());
}

#[test]
fn q_quits_during_an_action() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);

    harness.press(KeyCode::Char('q'));

    assert_eq!(harness.effects, [connect(known("home", 80), None), QUIT]);
}

fn scanning(networks: Vec<WifiNetwork>) -> Harness {
    let mut harness = Harness::with_networks(networks);
    harness.apply(BackendEvent::WifiScanStateChanged(true));
    harness
}

#[test]
fn b13_a_scan_blocks_no_key() {
    let mut known_network = scanning(vec![known("home", 80)]);
    known_network.press(KeyCode::Enter);
    assert_eq!(known_network.app.status_message(), "Connecting to home...");
    assert_eq!(known_network.effects, [connect(known("home", 80), None)]);

    let mut prompt = scanning(vec![secured("home", 80)]);
    prompt.press(KeyCode::Enter);
    assert_eq!(prompt.app.input_mode(), &prompt_for(secured("home", 80)));

    let mut editor = scanning(vec![known("home", 80)]);
    editor.press(KeyCode::Char('e'));
    assert!(editor.app.is_editing_config());

    let mut question = scanning(vec![known("home", 80)]);
    question.press(KeyCode::Char('d'));
    assert_eq!(question.app.status_message(), "Forget home?");
    assert!(matches!(
        question.app.input_mode(),
        InputMode::Confirm { .. }
    ));
}

/// Also if the scan begins while the dialog is open.
#[test]
fn b13_a_scan_does_not_hold_up_an_open_dialog() {
    let mut prompt = Harness::with_networks(vec![secured("home", 80)]);
    prompt.press(KeyCode::Enter);
    prompt.type_text("secret");
    prompt.apply(BackendEvent::WifiScanStateChanged(true));
    prompt.press(KeyCode::Enter);
    assert_eq!(prompt.app.input_mode(), &InputMode::Normal);
    assert_eq!(prompt.app.status_message(), "Connecting to home...");
    assert_eq!(
        prompt.effects,
        [connect(secured("home", 80), Some("secret"))]
    );

    let mut editor = Harness::with_networks(vec![secured("home", 80)]);
    editor.press(KeyCode::Char('e'));
    editor.apply(BackendEvent::WifiScanStateChanged(true));
    editor.press(KeyCode::Enter);
    assert!(!editor.app.is_editing_config());
    assert_eq!(
        editor.app.status_message(),
        "Profile saved, not in use until you connect again"
    );

    let (saved, joined) = (known("home", 80), connected("home", 80));
    for (network, key, status, effect) in [
        (
            saved.clone(),
            KeyCode::Char('d'),
            "Forgetting network home...",
            Effect::Forget { network: saved },
        ),
        (
            joined.clone(),
            KeyCode::Enter,
            "Disconnecting from home...",
            Effect::Disconnect { network: joined },
        ),
    ] {
        let mut question = Harness::with_networks(vec![network]);
        question.press(key);
        question.apply(BackendEvent::WifiScanStateChanged(true));
        question.press(KeyCode::Char('y'));
        assert_eq!(question.app.status_message(), status);
        assert_eq!(question.effects, [effect]);
    }
}

/// Leaving out the scan must not leave out the action.
#[test]
fn an_action_blocks_others_during_a_scan_too() {
    let mut harness = scanning(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);

    for code in [KeyCode::Enter, KeyCode::Char('e'), KeyCode::Char('d')] {
        harness.press(code);
        assert_eq!(harness.app.status_message(), "Please wait...", "{code:?}");
        assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    }
    assert_eq!(harness.effects, [connect(known("home", 80), None)]);
}
