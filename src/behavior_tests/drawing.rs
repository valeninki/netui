//! When netui draws: after an event or a key, and when the time changes what is shown. Not
//! otherwise, or it would do the same work 20 times per second.

use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::{Terminal, backend::TestBackend};
use tokio::sync::mpsc;

use crate::{
    app::{App, NEWS_DURATION},
    backend::bus::Bus,
    event::{BackendEvent, KeepQuestion},
    run_app, runtime,
};

/// Longer than a few ticks of the loop.
const A_WHILE: Duration = Duration::from_millis(400);

fn key(character: char) -> Event {
    Event::Key(KeyEvent::from(KeyCode::Char(character)))
}

/// Runs netui for `time`, with `event` from the terminal after [`A_WHILE`]. Returns the last screen
/// that it has drawn, and how many it has drawn.
async fn run_for(time: Duration, app: App, event: Option<Event>) -> (String, usize) {
    let mut terminal = Terminal::new(TestBackend::new(136, 12)).expect("test terminal");
    let started = Instant::now();
    let mut event = event;
    let next_event = || Ok(event.take_if(|_| started.elapsed() >= A_WHILE));

    let ended = tokio::time::timeout(time, run_app(&mut terminal, app, next_event)).await;

    assert!(ended.is_err(), "netui has quit");
    let screen = terminal.backend().to_string();
    let mut count = 0;
    terminal
        .draw(|frame| count = frame.count())
        .expect("test terminal");
    (screen, count)
}

/// With a message in the footer that is new, and a scan that does not end.
fn scanning_with_news() -> App {
    let mut app = App::new(Bus::default());
    app.apply_backend_event(BackendEvent::WifiScanStateChanged(true));
    app.toggle_show_ipv6();
    app
}

#[tokio::test]
async fn an_idle_screen_is_drawn_once() {
    let (screen, count) = run_for(A_WHILE * 3, App::new(Bus::default()), None).await;

    assert!(screen.contains("Waiting for backend updates"), "{screen}");
    assert_eq!(count, 1);
}

#[tokio::test]
async fn an_event_a_key_and_a_new_size_are_drawn_at_once() {
    let (screen, count) = run_for(A_WHILE * 2, App::new(Bus::default()), Some(key('6'))).await;
    assert!(screen.contains("IPv6 display"), "{screen}");
    assert_eq!(count, 2);

    let resize = Some(Event::Resize(136, 12));
    let (_, count) = run_for(A_WHILE * 2, App::new(Bus::default()), resize).await;
    assert_eq!(count, 2);

    let app = App::new(Bus::default());
    let events = app.backend_event_sender();
    let send = async {
        tokio::time::sleep(A_WHILE).await;
        let progress = BackendEvent::ActionProgress("Connecting to home...".into());
        events.send(progress).await.expect("a running netui");
    };
    let ((screen, count), ()) = tokio::join!(run_for(A_WHILE * 2, app, None), send);
    assert!(screen.contains("Connecting to home..."), "{screen}");
    assert_eq!(count, 2);
}

/// Nobody presses a key, and nothing happens.
#[tokio::test]
async fn the_footer_changes_to_the_scan_by_itself() {
    let before = run_for(NEWS_DURATION - A_WHILE * 2, scanning_with_news(), None);
    let after = run_for(NEWS_DURATION + A_WHILE, scanning_with_news(), None);
    let ((before, count_before), (after, count_after)) = tokio::join!(before, after);

    assert!(before.contains("IPv6 display"), "{before}");
    assert!(!before.contains("Scanning..."), "{before}");
    assert_eq!(count_before, 1);
    assert!(after.contains("Scanning..."), "{after}");
    assert!(!after.contains("IPv6 display"), "{after}");
    // Once more if the time was over just between looking at the clock and drawing.
    assert!((2..=3).contains(&count_after), "{count_after}");
}

#[tokio::test]
async fn the_countdown_of_a_question_goes_on_by_itself() {
    let mut app = App::new(Bus::default());
    let (answer, _answered) = mpsc::channel(1);
    let question = KeepQuestion {
        ssid: Some("home".into()),
        interface: "wlan0".into(),
        settings: "DoT off".into(),
        doubts: Vec::new(),
        until: Instant::now() + Duration::from_millis(9500),
    };
    app.apply_backend_event(BackendEvent::KeepProfile { question, answer });

    let (screen, count) = run_for(Duration::from_secs(2), app, None).await;

    // It has said 10 and 9 before.
    assert!(screen.contains("Undone in 8 s."), "{screen}");
    assert!((3..=5).contains(&count), "{count}");
}

#[test]
fn netui_does_not_start_a_thread_for_every_core() {
    let runtime = runtime().expect("a runtime");

    assert_eq!(runtime.metrics().num_workers(), 2);
}
