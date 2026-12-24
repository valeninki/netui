//! `TestBackend` snapshots of both panes and the dialogs.
//!
//! The snapshots hold text only. Colors and the cursor are checked separately.

use crossterm::event::KeyCode;
use ratatui::{Terminal, backend::TestBackend, layout::Position, style::Color};

use super::{Harness, connected, ethernet, interface, known, loopback, open, secured};
use crate::{
    app::BackendEvent,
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
            "│Waiting for backend updates                              [q] Quit  [Tab] Pane  [↑↓/jk] Nav  [↵] Action  [e] Edit  [d] Forget  [6] IPv6│",
            "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn snapshot_with_the_wifi_pane_active() {
    // Not in AUDIT.md: the footer still says it is waiting although both lists arrived.
    let mut harness = populated();

    assert_eq!(
        screen(&mut harness, 136, 11),
        [
            "┌ Network Connections ──────────────────────────────────────┐┌ Network Interfaces ─────────────────────────────────────────────────────┐",
            "│> [ETH]   eth0                Carrier: On    192.0.2.2     ││[LOOP]   lo          loopback    Carrier: On    127.0.0.1                │",
            "│  [ETH]   eth1                Carrier: Off   no address    ││[ETH]    eth0        routable    Carrier: On    192.0.2.2                │",
            "│  [Wi-Fi] HomeNetwork           92% WPA-Personal connected ││[ETH]    eth1        no-carrier  Carrier: Off   no address               │",
            "│  [Wi-Fi] Office                71% WPA-Personal           ││[Wi-Fi]  wlan0       routable    Carrier: On    192.0.2.77               │",
            "│  [Wi-Fi] campus                45% WPA-Enterprise         ││[VPN]    wg0         degraded    Carrier: On    no address               │",
            "│  [Wi-Fi] a-network-name-th...  20% open                   ││[Other]  dummy0      dormant     Carrier: Off   no address               │",
            "└───────────────────────────────────────────────────────────┘└─────────────────────────────────────────────────────────────────────────┘",
            "┌ Status ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┐",
            "│Waiting for backend updates                              [q] Quit  [Tab] Pane  [↑↓/jk] Nav  [↵] Action  [e] Edit  [d] Forget  [6] IPv6│",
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
            "│IPv6 display: enabled                                    [q] Quit  [Tab] Pane  [↑↓/jk] Nav  [↵] Action  [e] Edit  [d] Forget  [6] IPv6│",
            "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
        ]
    );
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
fn snapshot_of_the_profile_editor_with_dhcp() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));

    assert_eq!(
        screen(&mut harness, 90, 14),
        [
            "┌ Netwo┌ Connection Profile: home ────────────────────────────────────────────────┐──────┐",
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
    harness.press(KeyCode::Down);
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
fn the_status_line_color_follows_its_kind() {
    let mut harness = Harness::new();
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "Waiting for"), Color::Green);

    harness.apply(BackendEvent::Error("bus gone".into()));
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "Error: bus gone"), Color::Red);

    harness.apply(BackendEvent::WifiScanStateChanged(true));
    let terminal = draw(&mut harness, 136, 8);
    assert_eq!(color_of(&terminal, "Scanning..."), Color::Cyan);
}

#[test]
fn b13_the_scanning_text_hides_the_wait_message() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.apply(BackendEvent::WifiScanStateChanged(true));
    harness.press(KeyCode::Char('d'));
    assert_eq!(harness.app.status_message(), "Please wait...");

    let screen = screen(&mut harness, 136, 8);

    row_with(&screen, "Scanning...");
    assert!(!screen.iter().any(|row| row.contains("Please wait")));
}

#[test]
fn b6_a_long_error_is_cut_off_in_the_footer() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::Error(format!(
        "{} the-reason",
        "x".repeat(200)
    )));

    let screen = screen(&mut harness, 136, 8);

    row_with(&screen, "Error: xxx");
    assert!(!screen.iter().any(|row| row.contains("the-reason")));
}

/// An SSID that would retitle the terminal window.
const HOSTILE_SSID: &str = "evil\u{1b}]0;owned\u{7}";

#[test]
fn s2_control_characters_in_an_ssid_reach_the_network_list() {
    let mut harness = Harness::with_networks(vec![secured(HOSTILE_SSID, 80)]);

    let screen = screen(&mut harness, 136, 8);

    assert!(row_with(&screen, "[Wi-Fi]").contains('\u{1b}'));
}

#[test]
fn s2_control_characters_in_an_ssid_reach_the_dialog_titles() {
    let mut password = Harness::with_networks(vec![secured(HOSTILE_SSID, 80)]);
    password.press(KeyCode::Enter);
    let password_screen = screen(&mut password, 136, 12);
    assert!(row_with(&password_screen, "Password for").contains('\u{1b}'));

    let mut editor = Harness::with_networks(vec![secured(HOSTILE_SSID, 80)]);
    editor.press(KeyCode::Char('e'));
    let editor_screen = screen(&mut editor, 136, 14);
    assert!(row_with(&editor_screen, "Connection Profile:").contains('\u{1b}'));
}

#[test]
fn the_footer_strips_control_characters_from_an_ssid() {
    let mut harness = Harness::with_networks(vec![secured(HOSTILE_SSID, 80)]);
    harness.press(KeyCode::Enter);

    let screen = screen(&mut harness, 136, 12);

    let footer = row_with(&screen, "Enter password for");
    assert!(!footer.contains(char::is_control));
}
