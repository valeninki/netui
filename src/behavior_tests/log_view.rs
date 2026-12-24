//! The log view: its keys, what it draws, and what gets into the log.

use crossterm::event::KeyCode;
use ratatui::{Terminal, backend::TestBackend};
use tokio::sync::{mpsc, watch};

use super::{
    Harness, known,
    mock_bus::{
        PrivateBus,
        iwd::{MockIwd, network, station},
        wait_for_event,
    },
    secured,
};
use crate::{
    app::{App, BACKEND_EVENT_CHANNEL_CAPACITY, BackendEvent, InputMode, Source},
    backend::{WifiBackend, bus::Timeouts, detect_wifi_backend},
    handle_terminal_event, render,
};

fn screen(harness: &mut Harness, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render(frame, &mut harness.app))
        .expect("draw");
    terminal.backend().to_string()
}

fn with_entries(count: usize) -> Harness {
    let mut harness = Harness::new();
    for entry in 0..count {
        harness.apply(BackendEvent::Log(format!("entry-{entry:02}")));
    }
    harness
}

fn log(harness: &mut Harness, message: &str) {
    harness.apply(BackendEvent::Log(message.into()));
}

#[test]
fn l_opens_the_log_and_l_or_escape_close_it() {
    for open in [KeyCode::Char('l'), KeyCode::Char('L')] {
        for close in [KeyCode::Char('l'), KeyCode::Char('L'), KeyCode::Esc] {
            let mut harness = Harness::new();

            harness.press(open);
            assert_eq!(harness.app.input_mode(), &InputMode::Log { scroll: 0 });
            harness.press(close);

            assert_eq!(harness.app.input_mode(), &InputMode::Normal, "{close:?}");
            assert!(!harness.app.should_quit());
        }
    }
}

#[test]
fn q_still_quits_from_the_log() {
    let mut harness = Harness::new();
    harness.press(KeyCode::Char('l'));

    harness.press(KeyCode::Char('q'));

    assert!(harness.app.should_quit());
}

#[test]
fn keys_do_not_act_on_the_panes_behind_the_log() {
    let mut harness = Harness::with_networks(vec![known("home", 90), known("work", 80)]);
    harness.press(KeyCode::Char('l'));

    for code in [
        KeyCode::Enter,
        KeyCode::Char('d'),
        KeyCode::Char('y'),
        KeyCode::Char('e'),
        KeyCode::Down,
        KeyCode::Tab,
        KeyCode::Char('6'),
    ] {
        harness.press(code);
    }

    assert!(matches!(harness.app.input_mode(), InputMode::Log { .. }));
    assert_eq!(harness.selected_wifi_row(), Some(0));
    assert!(!harness.app.show_ipv6());
    assert_eq!(harness.spawned(), 0);
}

#[test]
fn escape_closes_the_log_without_canceling_a_running_action() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.press(KeyCode::Char('l'));

    harness.press(KeyCode::Esc);

    assert_eq!(harness.app.input_mode(), &InputMode::Normal);
    assert_eq!(harness.app.status_message(), "Connecting to home...");
}

#[test]
fn l_is_text_in_the_password_prompt() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Enter);

    harness.type_text("lL");

    assert_eq!(harness.app.input_buffer(), "lL");
}

#[test]
fn the_log_shows_the_newest_entries_and_scrolls_back_to_the_oldest() {
    let mut harness = with_entries(30);
    harness.press(KeyCode::Char('l'));

    // Ten rows of text: the footer and the border take the rest.
    let newest = screen(&mut harness, 60, 15);
    assert!(newest.contains("entry-29") && newest.contains("entry-20"));
    assert!(!newest.contains("entry-19"), "{newest}");

    harness.press(KeyCode::Up);
    let back = screen(&mut harness, 60, 15);
    assert!(back.contains("entry-19") && !back.contains("entry-29"));

    // Far past the first entry, and then straight back down again.
    for _ in 0..5 {
        harness.press(KeyCode::PageUp);
    }
    let oldest = screen(&mut harness, 60, 15);
    assert!(oldest.contains("entry-00") && oldest.contains("entry-09"));
    assert_eq!(harness.app.input_mode(), &InputMode::Log { scroll: 20 });

    harness.press(KeyCode::PageDown);
    harness.press(KeyCode::Char('j'));
    let back = screen(&mut harness, 60, 15);
    assert!(back.contains("entry-20") && !back.contains("entry-21"));
}

#[test]
fn an_entry_that_arrives_is_shown_while_the_view_is_at_the_bottom() {
    let mut harness = with_entries(30);
    harness.press(KeyCode::Char('l'));
    screen(&mut harness, 60, 15);

    log(&mut harness, "just-now");

    assert!(screen(&mut harness, 60, 15).contains("just-now"));
}

#[test]
fn long_entries_are_wrapped_between_words() {
    let mut harness = Harness::new();
    log(&mut harness, "alpha bravo charlie delta echo foxtrot");
    log(&mut harness, "界界界界界界界界界界界界界界界界 end");
    harness.press(KeyCode::Char('l'));

    // 18 columns inside the border.
    let screen = screen(&mut harness, 20, 16);

    for row in ["│alpha bravo ", "│  charlie delta ", "│  echo foxtrot "] {
        assert!(screen.contains(row), "{row}\n{screen}");
    }
    let wide = screen.matches('界').count();
    assert_eq!(wide, 16, "{screen}");
    assert!(screen.contains("end"), "{screen}");
}

#[test]
fn the_log_can_be_drawn_at_any_size() {
    let mut harness = Harness::new();
    log(&mut harness, "a 界界 long-word-without-any-break-in-it  ");
    harness.press(KeyCode::Char('l'));

    // `TestBackend` itself cannot be drawn at no size at all.
    for width in 1..40 {
        for height in 1..10 {
            screen(&mut harness, width, height);
        }
    }
}

#[test]
fn the_log_view_says_so_when_there_is_nothing_in_it() {
    let mut harness = Harness::new();
    harness.press(KeyCode::Char('l'));

    let screen = screen(&mut harness, 90, 10);

    assert!(screen.contains("Nothing has been logged yet"), "{screen}");
    assert!(screen.contains("[Esc/l] Close  [q] Quit"), "{screen}");
}

#[test]
fn hostile_text_is_sanitized_in_the_log_view() {
    let mut harness = Harness::new();
    harness.apply(BackendEvent::Failed {
        source: Source::Wifi,
        error: "a\u{1b}]0;x\u{7}\r\n\u{202e}b".into(),
    });
    harness.press(KeyCode::Char('l'));

    let screen = screen(&mut harness, 90, 10);

    assert!(screen.contains("[Wi-Fi] Error: a�]0;x����b"), "{screen}");
    assert!(!screen.contains(['\u{1b}', '\u{7}', '\u{202e}']));
}

/// Types a passphrase for `home` and waits until the connection has ended.
async fn join(app: &mut App, passphrase: &str) {
    let press = |app: &mut App, code| {
        let key = crossterm::event::KeyEvent::from(code);
        handle_terminal_event(app, crossterm::event::Event::Key(key));
    };
    press(app, KeyCode::Enter);
    for character in passphrase.chars() {
        press(app, KeyCode::Char(character));
    }
    press(app, KeyCode::Enter);
    while app.action_is_running() {
        let event = app.recv_backend_event().await.expect("event");
        app.apply_backend_event(event);
    }
}

#[tokio::test]
async fn a_passphrase_never_reaches_the_log() {
    let private = PrivateBus::start();
    let home = network("home", "psk", -4000);
    let iwd = MockIwd::start(&private, vec![station(3, vec![home])], Vec::new()).await;
    let bus = private.bus(Timeouts::default());
    let mut app = App::new(bus.clone());
    let backend = detect_wifi_backend(&bus, bus.timeouts.call)
        .await
        .unwrap()
        .expect("a running backend");
    super::list_networks(&mut app, backend.get_networks().await.unwrap());
    // Strict DNS-over-TLS, so that there is a DNS entry as well.
    for code in [
        KeyCode::Char('e'),
        KeyCode::Up,
        KeyCode::Left,
        KeyCode::Enter,
    ] {
        let key = crossterm::event::KeyEvent::from(code);
        handle_terminal_event(&mut app, crossterm::event::Event::Key(key));
    }

    join(&mut app, "wrong battery").await;
    assert!(app.status_is_error());
    join(&mut app, "correct horse").await;
    assert_eq!(app.status_message(), "DoT pending. Connected to home");
    // The DNS policy is set after the action has ended.
    while !app.logs().any(|entry| entry.starts_with("[DNS]")) {
        let event = app.recv_backend_event().await.expect("event");
        app.apply_backend_event(event);
    }

    assert_eq!(iwd.passphrases().len(), 2);
    for entry in app.logs() {
        assert!(!entry.contains("wrong battery"), "{entry}");
        assert!(!entry.contains("correct horse"), "{entry}");
    }
}

#[tokio::test]
async fn the_listener_reports_that_a_scan_request_worked() {
    let private = PrivateBus::start();
    let home = network("home", "psk", -4000);
    let _iwd = MockIwd::start(&private, vec![station(3, vec![home])], Vec::new()).await;
    let bus = private.bus(Timeouts::default());
    let backend = detect_wifi_backend(&bus, bus.timeouts.call)
        .await
        .unwrap()
        .expect("a running backend");
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let actions_ended = watch::Sender::new(0);
    let listener = backend.spawn_listener(sender, actions_ended.subscribe());

    wait_for_event(
        &mut events,
        |event| matches!(event, BackendEvent::Recovered(Source::WifiScan)).then_some(()),
        async || {},
    )
    .await;
    listener.abort();
}
