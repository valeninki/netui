//! Quitting and canceling: what netui still waits for, and what it undoes first.
//!
//! The first tests drive netui with keys in this process. The others run it in another one, on a
//! terminal of its own, because there the keys, the signals and the screen are real.

use std::{
    fs::File,
    io::{Read, Write},
    net::Shutdown,
    os::unix::{net::UnixStream, process::ExitStatusExt},
    process::{Child, ExitStatus},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::Instant,
};

use crossterm::event::KeyCode;
use rustix::{
    process::{Pid, Signal, kill_process},
    termios::{LocalModes, tcgetattr},
};

use super::{
    Harness,
    hangup::{self, start_netui},
    mock_bus::{dns::Polkit, dns::Setup, iwd::Radio},
    session::{Session, TIMEOUTS, soon},
    unkept::{
        GLOBAL, MARKER, OFF, UNDONE, control_c, patient_session, soon_or_later, unmanaged, wait_for,
    },
};
use crate::{
    app::InputMode,
    event::{BackendEvent, Effect, Ending},
};

const WAITING: &str = "Quitting once the DoT mode is undone. Ctrl-C quits at once";
const SET_AND_UNDONE: [&str; 2] = [r#"resolved "no""#, r#"resolved """#];

impl Session {
    fn press_control_c(&mut self) {
        self.netui.handle_terminal_event(control_c());
    }

    /// Waits for the status without applying it, as if netui had not looked yet.
    async fn until_status_is_queued(&self) {
        soon("joined", || self.is_connected()).await;
        tokio::time::sleep(TIMEOUTS.settle).await;
    }
}

/// DHCP is slow, so netui waits for a DNS server to tell whether the mode has an effect.
fn slow_check() -> Setup {
    Setup {
        servers_after: None,
        ..unmanaged()
    }
}

// ---------------------------------------------------------------------------
// Quitting
// ---------------------------------------------------------------------------

/// Whether there is something to wait for is not up to `App`.
#[test]
fn only_a_second_control_c_asks_to_quit_at_once() {
    let wait = || Effect::Quit { at_once: false };
    let mut harness = Harness::new();
    harness.event(control_c());
    assert!(!harness.app.should_quit() && !harness.app.is_quitting());
    harness.app.quit(Ending::OnceUndone);
    assert!(!harness.app.should_quit());
    // Asking again changes nothing, not even the footer.
    harness.app.show_wait_message();
    harness.app.quit(Ending::OnceUndone);
    assert_eq!(harness.app.status_message(), "Please wait...");

    harness.press(KeyCode::Char('q'));
    harness.event(control_c());
    let at_once = Effect::Quit { at_once: true };
    assert_eq!(harness.effects, [wait(), wait(), at_once]);

    let last_words = || Some("not undone".to_owned());
    harness.app.quit(Ending::Now {
        last_words: last_words(),
    });
    assert!(harness.app.should_quit());
    // Another `q` in the same tick.
    harness.app.quit(Ending::Now { last_words: None });
    assert_eq!(harness.app.take_last_words(), last_words());
}

/// Only Ctrl-C gives up the undo.
#[tokio::test]
async fn other_keys_do_not_hurry_netui_while_it_undoes_the_mode() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;

    session.press_control_c();
    assert_eq!(session.netui.app.input_mode(), &InputMode::Normal);
    for code in [KeyCode::Char('q'), KeyCode::Esc] {
        session.press(code);
        assert!(!session.netui.app.should_quit(), "{code:?}");
        assert_eq!(session.status(), (WAITING, false), "{code:?}");
    }
    session.press(KeyCode::Enter);
    assert_eq!(session.status(), ("Please wait...", false));
    session.until_action_ends().await;

    assert!(session.netui.app.should_quit());
    assert_eq!(session.netui.app.take_last_words(), None);
    assert_eq!(session.dns.calls(), SET_AND_UNDONE);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    session.assert_nothing_is_left();
}

/// While the mode is checked, there is no question that quitting could answer.
#[tokio::test]
async fn quitting_from_the_log_undoes_the_mode_too() {
    let mut session = patient_session(slow_check(), None).await;
    session.start_connection("home");
    soon("the mode is set", || session.dns.mode_in_use() == "no").await;
    session.press(KeyCode::Char('l'));

    session.press(KeyCode::Char('q'));

    assert!(!session.netui.app.should_quit());
    assert!(session.netui.app.is_quitting());
    session
        .apply_until(|event| matches!(event, BackendEvent::ActionCompleted(_)))
        .await;
    assert!(session.netui.app.should_quit());
    assert_eq!(session.netui.app.take_last_words(), None);
    assert_eq!(session.dns.calls(), SET_AND_UNDONE);
    session.assert_nothing_is_left();
}

/// It is undone, but netui has not taken the status yet.
#[tokio::test]
async fn a_second_q_quits_as_soon_as_the_mode_is_undone() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;
    session.press_control_c();
    soon("undone", || session.dns.calls().len() == 2).await;
    tokio::time::sleep(TIMEOUTS.settle * 2).await;
    assert!(!session.netui.app.should_quit());

    session.press(KeyCode::Char('q'));

    assert!(session.netui.app.should_quit());
    assert_eq!(session.netui.app.take_last_words(), None);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

/// Whatever waits for a password there is not on trial. The marker stays for the next start.
#[tokio::test]
async fn quitting_does_not_wait_for_what_an_earlier_netui_has_left() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;
    session.dns.set_polkit(Polkit::Denies);
    session.undo().await;
    session.dns.set_polkit(Polkit::Waits);
    session.restart();
    session.netui.undo_leftovers();
    assert!(session.netui.app.is_busy());

    session.press_control_c();

    assert!(session.netui.app.should_quit());
    assert_eq!(session.netui.app.take_last_words(), None);
    assert_ne!(session.private.read(MARKER), "");
}

// ---------------------------------------------------------------------------
// Canceling
// ---------------------------------------------------------------------------

#[tokio::test]
async fn escape_while_the_mode_is_checked_undoes_it_and_netui_goes_on() {
    let mut session = patient_session(slow_check(), None).await;
    session.start_connection("home");
    soon("the mode is set", || session.dns.mode_in_use() == "no").await;

    session.press(KeyCode::Esc);
    assert_eq!(session.status(), ("Canceling...", false));
    session.until_action_ends().await;

    assert_eq!(session.status(), UNDONE);
    assert!(!session.netui.app.should_quit() && !session.netui.app.is_quitting());
    assert_eq!(session.dns.calls(), SET_AND_UNDONE);
    session.assert_nothing_is_left();
}

/// Neither from an action that was canceled, nor if Esc came when that one had ended.
#[tokio::test]
async fn canceling_does_not_reach_the_next_action() {
    let mut session = Session::start(unmanaged(), None).await;
    session.iwd.set_radio(Radio {
        joining: TIMEOUTS.join * 2,
        ..Radio::default()
    });
    session.start_connection("home");
    session.press(KeyCode::Esc);
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    assert_eq!(session.status(), ("Connection to home canceled", false));

    session.iwd.set_radio(Radio::default());
    session.start_connection("home");
    session.until_status_is_queued().await;
    session.press(KeyCode::Esc);
    assert_eq!(session.status(), ("Canceling...", false));
    session.until_action_ends().await;
    assert_eq!(session.status(), ("Connected to home", false));

    session.connect("cafe").await;
    assert_eq!(session.status(), ("Connected to cafe", false));
}

// ---------------------------------------------------------------------------
// On a terminal
// ---------------------------------------------------------------------------

const ENTER_SCREEN: &str = "\x1b[?1049h";
const LEAVE_SCREEN: &str = "\x1b[?1049l";
const CONTROL_C: &[u8] = b"\x03";

/// Another netui, whose screen is read all the time, or it would wait for room to draw.
struct Running {
    netui: Child,
    screen: File,
    shown: Arc<Mutex<Vec<u8>>>,
}

impl Running {
    /// It lists `eduroam`.
    async fn start(session: &Session) -> Self {
        let (netui, screen) = start_netui(session, true, None);
        let output = screen.try_clone().expect("the screen");
        Self::showing(netui, screen, output).await
    }

    async fn showing(netui: Child, screen: File, mut output: impl Read + Send + 'static) -> Self {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let all = shown.clone();
        thread::spawn(move || {
            let mut chunk = [0; 4096];
            // Fails once netui has ended.
            while let Ok(length @ 1..) = output.read(&mut chunk) {
                let mut all = all.lock().unwrap_or_else(PoisonError::into_inner);
                all.extend_from_slice(&chunk[..length]);
            }
        });
        let running = Self {
            netui,
            screen,
            shown,
        };
        running.until_shown("eduroam").await;
        running
    }

    fn shows(&self, text: &str) -> bool {
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&shown).contains(text)
    }

    async fn until_shown(&self, text: &str) {
        soon_or_later(text, || self.shows(text)).await;
    }

    fn press(&mut self, keys: &[u8]) {
        self.screen.write_all(keys).expect("a key");
    }

    /// Until netui asks whether to keep the mode of `eduroam`, which is Off.
    async fn until_asked(&mut self) {
        self.press(b"\r");
        self.until_shown("Undone").await;
    }

    fn signal(&self, signal: Signal) {
        let netui = Pid::from_child(&self.netui);
        kill_process(netui, signal).expect("a running netui");
    }

    /// How it ended, and what it said. The terminal has to be as it was before.
    async fn until_ended(self) -> (ExitStatus, String) {
        let ended = wait_for(self.netui).await;
        let shown = self.shown.clone();
        let left = move || {
            let shown = shown.lock().unwrap_or_else(PoisonError::into_inner);
            let shown = String::from_utf8_lossy(&shown);
            shown.contains(ENTER_SCREEN) && shown.rfind(LEAVE_SCREEN) > shown.rfind(ENTER_SCREEN)
        };
        soon("the screen is left", left).await;
        let modes = tcgetattr(&self.screen).expect("a terminal").local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG));
        ended
    }
}

fn assert_ended_by_itself((status, said): &(ExitStatus, String)) {
    assert!(status.success(), "{status} {said}");
    assert!(said.contains("netui has ended by itself: Ok(())"), "{said}");
}

#[tokio::test]
async fn q_and_control_c_end_netui_on_a_terminal() {
    for key in [b"q", CONTROL_C] {
        let session = hangup::session().await;
        let mut netui = Running::start(&session).await;

        netui.press(key);

        let ended = netui.until_ended().await;
        assert_ended_by_itself(&ended);
        assert!(!ended.1.contains("netui: "), "{}", ended.1);
        assert!(session.dns.calls().is_empty());
    }
}

#[tokio::test]
async fn control_c_on_a_terminal_undoes_the_mode_once() {
    let session = hangup::session().await;
    let mut netui = Running::start(&session).await;
    netui.until_asked().await;
    assert_eq!(session.dns.mode_in_use(), "no");

    netui.press(CONTROL_C);

    let ended = netui.until_ended().await;
    assert_ended_by_itself(&ended);
    assert!(!ended.1.contains("netui: "), "{}", ended.1);
    assert_eq!(session.dns.calls(), SET_AND_UNDONE);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    session.assert_nothing_is_left();
}

/// In the question, `q` means nothing.
#[tokio::test]
async fn q_on_a_terminal_undoes_the_mode_that_is_checked() {
    let session = hangup::session().await;
    session.dns.change(|setup| setup.servers_after = None);
    let mut netui = Running::start(&session).await;
    netui.press(b"\r");
    soon_or_later("the mode is set", || session.dns.mode_in_use() == "no").await;

    netui.press(b"q");

    let ended = netui.until_ended().await;
    assert_ended_by_itself(&ended);
    assert_eq!(session.dns.calls(), SET_AND_UNDONE);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    session.assert_nothing_is_left();
}

#[tokio::test]
async fn a_second_control_c_on_a_terminal_leaves_the_rest_to_the_next_start() {
    let session = hangup::session().await;
    let mut netui = Running::start(&session).await;
    netui.until_asked().await;
    session.dns.set_polkit(Polkit::Waits);

    netui.press(CONTROL_C);
    soon("polkit asks", || session.dns.calls().len() == 2).await;
    let pressed = Instant::now();
    netui.press(CONTROL_C);

    let ended = netui.until_ended().await;
    assert!(pressed.elapsed() < TIMEOUTS.authorize, "{}", ended.1);
    assert_ended_by_itself(&ended);
    let warning =
        "netui: The DoT mode of wlan3 was not undone. The next start of netui tries again";
    assert!(ended.1.contains(warning), "{}", ended.1);
    assert_ne!(session.private.read(MARKER), "");
}

/// The signals do not go through the keys, so they must not depend on how those quit.
#[tokio::test]
async fn a_signal_undoes_the_mode_once_also_while_netui_quits() {
    for signal in [Signal::TERM, Signal::INT, Signal::HUP] {
        let session = hangup::session().await;
        let mut netui = Running::start(&session).await;
        netui.until_asked().await;
        netui.signal(signal);
        let (status, said) = netui.until_ended().await;
        assert_eq!(status.signal(), Some(signal.as_raw()), "{said}");
        assert!(!said.contains("netui: "), "{said}");
        assert_eq!(session.dns.calls(), SET_AND_UNDONE);
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
        session.assert_nothing_is_left();
    }

    // The action waits for a password, and the signal does not wait for the action.
    let session = hangup::session().await;
    let mut netui = Running::start(&session).await;
    netui.until_asked().await;
    session.dns.set_polkit(Polkit::Waits);
    netui.press(CONTROL_C);
    soon("polkit asks", || session.dns.calls().len() == 2).await;
    session.dns.set_polkit(Polkit::Allows);
    netui.signal(Signal::TERM);
    let (status, said) = netui.until_ended().await;
    assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{said}");
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

/// Whoever is asked for a password must not be asked twice for the same undo.
#[tokio::test]
async fn netui_undoes_the_mode_once_if_it_cannot_draw() {
    let session = hangup::session().await;
    let (output, drawn) = UnixStream::pair().expect("a pair of sockets");
    let (netui, screen) = start_netui(&session, true, Some(drawn.into()));
    let reader = output.try_clone().expect("the screen");
    let mut netui = Running::showing(netui, screen, reader).await;
    netui.until_asked().await;

    output.shutdown(Shutdown::Both).expect("an open screen");

    // The test program needs the output as well, so its status says nothing about netui.
    let (_, said) = wait_for(netui.netui).await;
    assert!(said.contains("netui has ended by itself: Err("), "{said}");
    assert_eq!(session.dns.calls(), SET_AND_UNDONE, "{said}");
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    session.assert_nothing_is_left();
}
