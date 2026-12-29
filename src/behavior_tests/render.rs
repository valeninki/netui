//! `TestBackend` snapshots of both panes and the dialogs.
//!
//! The snapshots hold text only. Colors and the cursor are checked separately.

use crossterm::event::KeyCode;
use ratatui::{Terminal, backend::TestBackend, layout::Position, style::Color};

use super::{Harness, connected, ethernet, interface, known, loopback, open, secured};
use crate::{
    app::{BackendEvent, Source},
    backend::{NetworkInterface, OperationalState, WifiSecurity},
    render,
};

fn draw(harness: &mut Harness, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render(frame, &mut harness.app))
        .expect("draw");
    terminal
}

fn lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

fn screen(harness: &mut Harness, width: u16, height: u16) -> Vec<String> {
    lines(&draw(harness, width, height))
}

/// The one screen row that contains `text`.
fn row_with(screen: &[String], text: &str) -> String {
    let mut rows = screen.iter().filter(|row| row.contains(text));
    let row = rows
        .next()
        .unwrap_or_else(|| panic!("no row with {text:?}"));
    assert!(rows.next().is_none(), "several rows with {text:?}");
    row.clone()
}

/// Foreground color of the first cell of `text`. Every cell must hold one character.
fn color_of(terminal: &Terminal<TestBackend>, text: &str) -> Color {
    let (x, y) = lines(terminal)
        .iter()
        .enumerate()
        .find_map(|(y, row)| row.find(text).map(|byte| (row[..byte].chars().count(), y)))
        .unwrap_or_else(|| panic!("{text:?} is not on screen"));
    terminal.backend().buffer()[(x as u16, y as u16)].fg
}

fn failed(error: &str) -> BackendEvent {
    BackendEvent::Failed {
        source: Source::Networkd,
        error: error.into(),
    }
}

fn populated() -> Harness {
    let mut campus = secured("campus", 45);
    campus.security = WifiSecurity::WpaEnterprise;
    let mut harness = Harness::with_networks(vec![
        connected("HomeNetwork", 92),
        known("Office", 71),
        campus,
        open("a-network-name-that-is-too-long", 20),
    ]);
    harness.interfaces(vec![
        loopback(),
        interface_of("eth0", &["192.0.2.2", "2001:db8::2", "fe80::2"]),
        NetworkInterface {
            operational_state: OperationalState::NoCarrier,
            carrier: false,
            ..ethernet("eth1")
        },
        NetworkInterface {
            is_wireless: true,
            ..interface("wlan0", &["192.0.2.77"])
        },
        NetworkInterface {
            operational_state: OperationalState::Degraded,
            ..interface("wg0", &[])
        },
        NetworkInterface {
            operational_state: OperationalState::Dormant,
            carrier: false,
            ..interface("dummy0", &[])
        },
    ]);
    harness
}

fn interface_of(name: &str, addresses: &[&str]) -> NetworkInterface {
    NetworkInterface {
        is_wired: true,
        ..interface(name, addresses)
    }
}

#[test]
fn snapshot_of_empty_panes() {
    let mut harness = Harness::new();

    assert_eq!(
        screen(&mut harness, 136, 8),
        [
            "┌ Network Connections ──────────────────────────────────────┐┌ Network Interfaces ─────────────────────────────────────────────────────┐",
            "│No Ethernet or Wi-Fi connections found                     ││No interfaces reported by systemd-networkd                               │",
            "│                                                           ││                                                                         │",
            "│                                                           ││                                                                         │",
            "└───────────────────────────────────────────────────────────┘└─────────────────────────────────────────────────────────────────────────┘",
            "┌ Status ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┐",
            "│Waiting for backend updates                     [q] Quit  [Tab] Pane  [↑↓/jk] Nav  [↵] Action  [e] Edit  [d] Forget  [l] Log  [6] IPv6│",
            "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn snapshot_with_the_wifi_pane_active() {
    let mut harness = populated();

    assert_eq!(
        screen(&mut harness, 136, 11),
        [
            "┌ Network Connections ──────────────────────────────────────┐┌ Network Interfaces ─────────────────────────────────────────────────────┐",
            "│  [ETH]   eth0                Carrier: On    192.0.2.2     ││[LOOP]   lo          loopback    Carrier: On    127.0.0.1                │",
            "│  [ETH]   eth1                Carrier: Off   no address    ││[ETH]    eth0        routable    Carrier: On    192.0.2.2                │",
            "│> [Wi-Fi] HomeNetwork           92% WPA-Personal connected ││[ETH]    eth1        no-carrier  Carrier: Off   no address               │",
            "│  [Wi-Fi] Office                71% WPA-Personal           ││[Wi-Fi]  wlan0       routable    Carrier: On    192.0.2.77               │",
            "│  [Wi-Fi] campus                45% WPA-Enterprise         ││[VPN]    wg0         degraded    Carrier: On    no address               │",
            "│  [Wi-Fi] a-network-name-th...  20% open                   ││[Other]  dummy0      dormant     Carrier: Off   no address               │",
            "└───────────────────────────────────────────────────────────┘└─────────────────────────────────────────────────────────────────────────┘",
            "┌ Status ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┐",
            "│Ready                                           [q] Quit  [Tab] Pane  [↑↓/jk] Nav  [↵] Action  [e] Edit  [d] Forget  [l] Log  [6] IPv6│",
            "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn snapshot_with_the_interfaces_pane_active_and_ipv6_shown() {
    let mut harness = populated();
    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Char('6'));

    assert_eq!(
        screen(&mut harness, 136, 11),
        [
            "┌ Network Connections ──────────────────────────────────────┐┌ Network Interfaces ─────────────────────────────────────────────────────┐",
            "│[ETH]   eth0                Carrier: On    192.0.2.2, 2001:││> [LOOP]   lo          loopback    Carrier: On    127.0.0.1              │",
            "│[ETH]   eth1                Carrier: Off   no address      ││  [ETH]    eth0        routable    Carrier: On    192.0.2.2, 2001:db8::2 │",
            "│[Wi-Fi] HomeNetwork           92% WPA-Personal connected   ││  [ETH]    eth1        no-carrier  Carrier: Off   no address             │",
            "│[Wi-Fi] Office                71% WPA-Personal             ││  [Wi-Fi]  wlan0       routable    Carrier: On    192.0.2.77             │",
            "│[Wi-Fi] campus                45% WPA-Enterprise           ││  [VPN]    wg0         degraded    Carrier: On    no address             │",
            "│[Wi-Fi] a-network-name-th...  20% open                     ││  [Other]  dummy0      dormant     Carrier: Off   no address             │",
            "└───────────────────────────────────────────────────────────┘└─────────────────────────────────────────────────────────────────────────┘",
            "┌ Status ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┐",
            "│IPv6 display: enabled                           [q] Quit  [Tab] Pane  [↑↓/jk] Nav  [↵] Action  [e] Edit  [d] Forget  [l] Log  [6] IPv6│",
            "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn the_footer_offers_to_cancel_only_while_an_action_runs() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    assert!(!row_with(&screen(&mut harness, 90, 12), "[q] Quit").contains("Cancel"));

    harness.press(KeyCode::Enter);
    let footer = row_with(&screen(&mut harness, 90, 12), "Connecting to home...");
    assert!(footer.contains("[Esc] Cancel  [q] Quit"), "{footer}");
    // Still there when little else fits.
    row_with(&screen(&mut harness, 50, 12), "[Esc] Cancel  [q] Quit");

    harness.apply(BackendEvent::ActionCompleted(Ok("done".into())));
    row_with(&screen(&mut harness, 90, 12), "[e] Edit");
}

#[test]
fn snapshot_of_the_password_dialog() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.type_text("hunter2");

    assert_eq!(
        screen(&mut harness, 90, 12),
        [
            "┌ Network Connections ──────────────────┐┌ Network Interfaces ───────────────────────────┐",
            "│> [Wi-Fi] home                  80% WPA││No interfaces reported by systemd-networkd     │",
            "│                                       ││                                               │",
            "│              ┌ Password for home ───────────────────────────────────────┐              │",
            "│              │Password: *******                                         │              │",
            "│              │Enter to connect, Esc to cancel                           │              │",
            "│              └──────────────────────────────────────────────────────────┘              │",
            "│                                       ││                                               │",
            "└───────────────────────────────────────┘└───────────────────────────────────────────────┘",
            "┌ Status ────────────────────────────────────────────────────────────────────────────────┐",
            "│Enter password for home                                        [↵] Connect  [Esc] Cancel│",
            "└────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn snapshot_of_the_forget_dialog() {
    let mut harness = Harness::with_networks(vec![connected("home", 80)]);
    harness.press(KeyCode::Char('d'));

    assert_eq!(
        screen(&mut harness, 90, 14),
        [
            "┌ Network Connections ──────────────────┐┌ Network Interfaces ───────────────────────────┐",
            "│> [Wi-Fi] home                  80% WPA││No interfaces reported by systemd-networkd     │",
            "│     ┌ Forget this network? ──────────────────────────────────────────────────────┐     │",
            "│     │Network  : \"home\"                                                           │     │",
            "│     │Security : WPA-Personal                                                     │     │",
            "│     │The saved profile and its passphrase are deleted.                           │     │",
            "│     │You are connected to it now and will go offline.                            │     │",
            "│     │y to confirm, n or Esc to cancel                                            │     │",
            "│     └────────────────────────────────────────────────────────────────────────────┘     │",
            "│                                       ││                                               │",
            "└───────────────────────────────────────┘└───────────────────────────────────────────────┘",
            "┌ Status ────────────────────────────────────────────────────────────────────────────────┐",
            "│Forget home?                                                         [y] Yes  [n/Esc] No│",
            "└────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn snapshot_of_the_disconnect_dialog() {
    let mut harness = Harness::with_networks(vec![connected("home", 80)]);
    harness.press(KeyCode::Enter);

    assert_eq!(
        screen(&mut harness, 90, 14),
        [
            "┌ Network Connections ──────────────────┐┌ Network Interfaces ───────────────────────────┐",
            "│> [Wi-Fi] home                  80% WPA││No interfaces reported by systemd-networkd     │",
            "│                                       ││                                               │",
            "│     ┌ Disconnect from this network? ─────────────────────────────────────────────┐     │",
            "│     │Network  : \"home\"                                                           │     │",
            "│     │Security : WPA-Personal                                                     │     │",
            "│     │You are connected to it now and will go offline.                            │     │",
            "│     │y to confirm, n or Esc to cancel                                            │     │",
            "│     └────────────────────────────────────────────────────────────────────────────┘     │",
            "│                                       ││                                               │",
            "└───────────────────────────────────────┘└───────────────────────────────────────────────┘",
            "┌ Status ────────────────────────────────────────────────────────────────────────────────┐",
            "│Disconnect from home?                                                [y] Yes  [n/Esc] No│",
            "└────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn the_confirmation_names_the_network_in_full() {
    // The longest name there is. The list cuts it off after 17 characters.
    let long = "a-name-of-thirty-two-characters.";
    let mut harness = Harness::with_networks(vec![known(long, 80)]);
    harness.press(KeyCode::Char('d'));

    for width in [60, 136] {
        row_with(&screen(&mut harness, width, 14), &format!("\"{long}\""));
    }
}

#[test]
fn the_confirmation_tells_names_apart_that_are_drawn_the_same() {
    for (name, hex) in [("a\u{1}", "6101"), ("a\u{2}", "6102")] {
        let mut harness = Harness::with_networks(vec![known(name, 80)]);
        harness.press(KeyCode::Char('d'));
        let screen = screen(&mut harness, 90, 14);

        row_with(&screen, "Network  : \"a�\"");
        row_with(&screen, &format!("Hex name : {hex} "));
    }

    // Invisible characters that are replaced give a different name too.
    for (name, hex) in [
        ("H\u{34f}ome", "48cd8f6f6d65"),
        ("a\u{3164}", "61e385a4"),
        ("a\u{e0100}", "61f3a08480"),
        ("Home\u{fe0f}", "486f6d65efb88f"),
    ] {
        let mut harness = Harness::with_networks(vec![known(name, 80)]);
        harness.press(KeyCode::Char('d'));
        let screen = screen(&mut harness, 90, 14);

        row_with(&screen, &format!("Hex name : {hex} "));
    }

    let mut plain = Harness::with_networks(vec![known("Café ", 80)]);
    plain.press(KeyCode::Char('d'));
    let screen = screen(&mut plain, 90, 14);
    row_with(&screen, "Network  : \"Café \"");
    assert!(!screen.iter().any(|row| row.contains("Hex name")));
}

#[test]
fn snapshot_of_the_profile_editor_with_dhcp() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));

    assert_eq!(
        screen(&mut harness, 90, 14),
        [
            "┌ Netwo┌ Connection Profile: home on wlan0 ───────────────────────────────────────┐──────┐",
            "│> [Wi-│> Method          : DHCP                                                  │d     │",
            "│      │  IP address/CIDR : DHCP (disabled)                                       │      │",
            "│      │  Gateway         : DHCP (disabled)                                       │      │",
            "│      │  DNS servers     :                                                       │      │",
            "│      │  DoT mode        : Default                                               │      │",
            "│      │Tab/Up/Down navigate, Left/Right/Space toggle, Enter saves, Esc cancels   │      │",
            "│      │                                                                          │      │",
            "│      └──────────────────────────────────────────────────────────────────────────┘      │",
            "│                                       ││                                               │",
            "└───────────────────────────────────────┘└───────────────────────────────────────────────┘",
            "┌ Status ────────────────────────────────────────────────────────────────────────────────┐",
            "│Configure profile for home     [↑↓/Tab] Field  [←→/Space] Toggle  [↵] Save  [Esc] Cancel│",
            "└────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn snapshot_of_the_profile_editor_with_a_static_ethernet_profile() {
    let mut harness = Harness::new();
    harness.interfaces(vec![ethernet("eth0")]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Right);
    harness.press(KeyCode::Down);
    harness.type_text("192.0.2.10/24");
    harness.press(KeyCode::Down);
    harness.type_text("192.0.2.1");

    assert_eq!(
        screen(&mut harness, 90, 14),
        [
            "┌ Netwo┌ Connection Profile: eth0 ────────────────────────────────────────────────┐──────┐",
            "│> [ETH│  Method          : Static                                                │ On   │",
            "│      │  IP address/CIDR : 192.0.2.10/24                                         │      │",
            "│      │> Gateway         : 192.0.2.1                                             │      │",
            "│      │  DNS servers     :                                                       │      │",
            "│      │  DoT mode        : Default                                               │      │",
            "│      │Tab/Up/Down navigate, Left/Right/Space toggle, Enter saves, Esc cancels   │      │",
            "│      │                                                                          │      │",
            "│      └──────────────────────────────────────────────────────────────────────────┘      │",
            "│                                       ││                                               │",
            "└───────────────────────────────────────┘└───────────────────────────────────────────────┘",
            "┌ Status ────────────────────────────────────────────────────────────────────────────────┐",
            "│Configure profile for eth0     [↑↓/Tab] Field  [←→/Space] Toggle  [↵] Save  [Esc] Cancel│",
            "└────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn the_cursor_sits_after_the_text_being_edited() {
    let mut password = Harness::with_networks(vec![secured("home", 80)]);
    password.press(KeyCode::Enter);
    password.type_text("hunter2");
    assert_eq!(
        draw(&mut password, 90, 12).get_cursor_position().unwrap(),
        Position::new(33, 4)
    );

    let mut editor = Harness::with_networks(vec![secured("home", 80)]);
    editor.press(KeyCode::Char('e'));
    assert_eq!(
        draw(&mut editor, 90, 14).get_cursor_position().unwrap(),
        Position::new(32, 1)
    );
    editor.press(KeyCode::Down);
    editor.type_text("1.1.1.1");
    assert_eq!(
        draw(&mut editor, 90, 14).get_cursor_position().unwrap(),
        Position::new(35, 4)
    );
}

#[test]
fn the_active_pane_has_the_bright_border() {
    let mut harness = Harness::new();
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "┌ Network Connections"), Color::White);
    assert_eq!(color_of(&terminal, "┌ Network Interfaces"), Color::DarkGray);

    harness.press(KeyCode::Tab);
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(
        color_of(&terminal, "┌ Network Connections"),
        Color::DarkGray
    );
    assert_eq!(color_of(&terminal, "┌ Network Interfaces"), Color::White);
}

#[test]
fn rows_are_colored_by_their_state() {
    let terminal = draw(&mut populated(), 136, 11);

    for (text, color) in [
        ("Carrier: On", Color::Green),
        ("Carrier: Off", Color::Red),
        ("HomeNetwork", Color::Green),
        ("Office", Color::Reset),
        ("92%", Color::Green),
        ("45%", Color::Yellow),
        ("20%", Color::Red),
        ("routable", Color::Green),
        ("no-carrier", Color::Red),
        ("degraded", Color::Red),
        ("dormant", Color::Yellow),
        ("[VPN]", Color::Magenta),
    ] {
        assert_eq!(color_of(&terminal, text), color, "{text}");
    }
}

#[test]
fn b14_links_with_a_carrier_and_no_address_of_their_own_are_not_unknown() {
    let mut harness = Harness::new();
    let link = |name, operational_state, carrier| NetworkInterface {
        operational_state,
        carrier,
        ..ethernet(name)
    };
    harness.interfaces(vec![
        loopback(),
        link("eth0", OperationalState::Enslaved, true),
        link("eth1", OperationalState::Carrier, true),
        link("eth2", OperationalState::DegradedCarrier, true),
        link("eth3", OperationalState::Missing, false),
    ]);
    let terminal = draw(&mut harness, 136, 11);
    let screen = screen(&mut harness, 136, 11);

    for (row, color) in [
        ("loopback    Carrier: On ", Color::Cyan),
        ("enslaved    Carrier: On ", Color::Green),
        ("carrier     Carrier: On ", Color::Yellow),
        ("degraded-...Carrier: On ", Color::Yellow),
        ("missing     Carrier: Off", Color::Red),
    ] {
        row_with(&screen, row);
        assert_eq!(color_of(&terminal, row), color, "{row}");
    }
}

#[test]
fn the_status_line_color_follows_its_kind() {
    let mut harness = Harness::new();
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "Waiting for"), Color::Green);

    harness.apply(BackendEvent::WifiScanStateChanged(true));
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "Scanning..."), Color::Cyan);

    // Also during a scan.
    harness.apply(failed("bus gone"));
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "Error: bus gone"), Color::Red);

    harness.press(KeyCode::Char('6'));
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "IPv6 display"), Color::Green);
}

#[test]
fn b13_the_wait_message_is_shown_during_a_scan() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.apply(BackendEvent::WifiScanStateChanged(true));
    harness.press(KeyCode::Char('d'));
    assert_eq!(harness.app.status_message(), "Please wait...");

    let screen = screen(&mut harness, 136, 8);

    row_with(&screen, "Please wait...");
    assert!(!screen.iter().any(|row| row.contains("Scanning")));
}

#[test]
fn a_long_error_is_cut_off_in_the_footer_but_whole_in_the_log() {
    let mut harness = Harness::new();
    harness.apply(failed(&format!("{} the-reason", "x".repeat(200))));

    let screen = screen(&mut harness, 136, 8);

    row_with(&screen, "Error: xxx");
    assert!(!screen.iter().any(|row| row.contains("the-reason")));

    harness.press(KeyCode::Char('l'));
    let log = self::screen(&mut harness, 60, 14);
    row_with(&log, "the-reason");
    let shown: usize = log.iter().map(|row| row.matches('x').count()).sum();
    // All 200 of the error, plus those in the footer.
    assert!(shown >= 200, "{shown}");
}

/// Retitles the window (OSC), clears the screen (CSI, also with a C1 introducer), breaks
/// the line and reverses the text after it.
const HOSTILE: &str = "a\u{1b}]0;x\u{7}\u{1b}[2J\u{9b}2J\r\n\u{202e}b";
const HOSTILE_SHOWN: &str = "a�]0;x��[2J�2J���b";

/// Checks the whole screen, because a sequence only has to get through once.
fn assert_clean(screen: &[String]) {
    for row in screen {
        assert!(
            !row.contains(|c: char| c.is_control() || c == '\u{202e}'),
            "{row:?}"
        );
    }
}

#[test]
fn hostile_names_are_sanitized_in_both_lists() {
    let mut harness = Harness::with_networks(vec![secured(HOSTILE, 80)]);
    harness.interfaces(vec![ethernet(HOSTILE)]);

    let screen = screen(&mut harness, 136, 8);

    assert_clean(&screen);
    assert!(row_with(&screen, "[Wi-Fi]").contains(HOSTILE_SHOWN));
    // The left pane has 20 columns for the name of the link, the right pane 12.
    let ethernet_row = row_with(&screen, "[ETH]");
    assert!(ethernet_row.contains(HOSTILE_SHOWN));
    assert!(ethernet_row.contains("a�]0;x��[..."));
}

#[test]
fn hostile_names_are_sanitized_in_the_dialogs_and_their_status_lines() {
    let mut password = Harness::with_networks(vec![secured(HOSTILE, 80)]);
    password.press(KeyCode::Enter);
    let password_screen = screen(&mut password, 136, 12);
    assert_clean(&password_screen);
    for text in ["Password for", "Enter password for"] {
        row_with(&password_screen, &format!("{text} {HOSTILE_SHOWN}"));
    }

    let mut wifi_editor = Harness::with_networks(vec![secured(HOSTILE, 80)]);
    wifi_editor.press(KeyCode::Char('e'));
    let mut question = Harness::with_networks(vec![known(HOSTILE, 80)]);
    question.press(KeyCode::Char('d'));
    let question_screen = screen(&mut question, 136, 12);
    assert_clean(&question_screen);
    row_with(&question_screen, &format!("Network  : \"{HOSTILE_SHOWN}\""));
    row_with(&question_screen, &format!("Forget {HOSTILE_SHOWN}?"));

    let editor_screen = screen(&mut wifi_editor, 136, 14);
    assert_clean(&editor_screen);
    for text in ["Connection Profile:", "Configure profile for"] {
        row_with(&editor_screen, &format!("{text} {HOSTILE_SHOWN}"));
    }

    // Such an interface cannot have a profile, so only the refusal is shown.
    let mut refused = Harness::new();
    refused.interfaces(vec![ethernet(HOSTILE)]);
    refused.press(KeyCode::Char('e'));
    let refused_screen = screen(&mut refused, 136, 14);
    assert_clean(&refused_screen);
    row_with(&refused_screen, "Error: Interface name \"a\\u{1b}]0;x");
}

#[test]
fn hostile_text_in_a_profile_field_is_sanitized_and_keeps_the_cursor_in_place() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text(HOSTILE);

    let mut terminal = draw(&mut harness, 136, 14);

    let editor_screen = lines(&terminal);
    assert_clean(&editor_screen);
    let row = row_with(&editor_screen, "DNS servers");
    let end = row.find(HOSTILE_SHOWN).expect("field value") + HOSTILE_SHOWN.len();
    let column = row[..end].chars().count() as u16;
    assert_eq!(terminal.get_cursor_position().unwrap().x, column);
}

#[test]
fn hostile_text_is_sanitized_in_every_kind_of_status_message() {
    for event in [
        failed(HOSTILE),
        BackendEvent::ActionCompleted(Err(HOSTILE.into())),
        BackendEvent::ActionCompleted(Ok(format!("Connected to {HOSTILE}"))),
    ] {
        let mut harness = Harness::new();
        harness.apply(event);

        let screen = screen(&mut harness, 136, 8);

        assert_clean(&screen);
        row_with(&screen, HOSTILE_SHOWN);
    }
}

#[test]
fn a_newline_in_a_name_does_not_hide_the_rest_of_the_message() {
    let mut harness = Harness::new();
    harness.apply(failed("Wi-Fi network a\nb is gone"));

    row_with(
        &screen(&mut harness, 136, 8),
        "Error: Wi-Fi network a�b is gone",
    );
}

#[test]
fn ordinary_non_ascii_names_are_drawn_unchanged() {
    // Names of one-column characters, so that a row of cells reads like the name.
    for name in ["Café Zürich", "Кофейня", "בית קפה", "İstanbul"] {
        let mut harness = Harness::with_networks(vec![secured(name, 80)]);
        row_with(&screen(&mut harness, 136, 8), name);

        harness.press(KeyCode::Enter);
        row_with(
            &screen(&mut harness, 136, 12),
            &format!("Password for {name} "),
        );
    }
}
