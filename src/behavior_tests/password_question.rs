//! iwd asks for the passphrase of a saved network while netui connects to it (`AUDIT.md`, B10).
//!
//! It does so once after the saved passphrase has failed, and waits for the answer. Meanwhile, it
//! stays connected to the network before.

use std::time::{Duration, Instant};

use crossterm::event::KeyCode;

use super::{
    Harness, connect, known,
    mock_bus::{
        dns::Setup,
        helper::Script,
        iwd::{Radio, network, network_path},
    },
    session::{EVERYTHING, Session, TIMEOUTS},
};
use crate::{
    app::{App, InputMode},
    backend::bus::Timeouts,
    event::BackendEvent,
};

const CANCELED: &str = "net.connman.iwd.Agent.Error.Canceled";
const PASSPHRASE: &str = "correct horse";

fn home() -> String {
    network_path(3, "home", "psk")
}

fn prompt_is_open(app: &App) -> bool {
    matches!(app.input_mode(), InputMode::Input { network, .. } if network.ssid == "home")
}

fn assert_closed_and_wiped(app: &App) {
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert_eq!(app.input_buffer(), "");
    assert!(!app.action_asks_for_password());
}

impl Session {
    /// Connected to `work`. The passphrase of `home` has changed, and the saved one has just
    /// failed. That attempt is not in the calls of iwd that the tests look at.
    async fn with_changed_passphrase(timeouts: Timeouts) -> Self {
        let networks = vec![
            network("home", "psk", -4000).saved_with("previous horse"),
            network("work", "psk", -5000).connected(),
        ];
        let mut session = Self::with_networks(Setup::default(), None, networks).await;
        session.restart_with(timeouts);
        session.fail_with_saved_passphrase().await;
        session
    }

    async fn fail_with_saved_passphrase(&mut self) {
        self.connect("home").await;
        let (status, is_error) = self.status();
        assert!(status.contains("net.connman.iwd.Failed"), "{status}");
        assert!(is_error);
    }

    async fn connect_until_asked_for_password(&mut self) {
        self.start_connection("home");
        self.until_asked_for_password().await;
    }

    async fn until_asked_for_password(&mut self) {
        self.apply_until(|event| {
            if let BackendEvent::ActionCompleted(result) = event {
                panic!("netui did not ask: {result:?}");
            }
            matches!(event, BackendEvent::AskPassword { .. })
        })
        .await;
        assert!(prompt_is_open(&self.netui.app));
        assert_eq!(self.netui.app.input_buffer(), "");
    }

    fn type_text(&mut self, text: &str) {
        for character in text.chars() {
            self.press(KeyCode::Char(character));
        }
    }

    /// iwd was only refused, so that it has kept the connection to `work`.
    fn assert_nothing_has_changed(&self) {
        assert_eq!(self.iwd.joined(3)(), Some("work"));
        assert!(self.iwd.passphrases().is_empty());
        assert_eq!(self.iwd.registered_agents(), 0);
        let calls = self.iwd.calls();
        assert!(
            !calls.iter().any(|call| call.starts_with("Disconnect")),
            "{calls:?}"
        );
    }
}

fn join_within(millis: u64) -> Timeouts {
    Timeouts {
        join: Duration::from_millis(millis),
        ..TIMEOUTS
    }
}

#[tokio::test]
async fn a_new_password_is_used_in_the_attempt_that_asks_for_it() {
    let mut session = Session::with_changed_passphrase(TIMEOUTS).await;

    session.connect_until_asked_for_password().await;
    assert_eq!(
        session.status(),
        ("iwd asks for the password of home", false)
    );
    // It is still there while the user types.
    assert_eq!(session.iwd.joined(3)(), Some("work"));
    session.type_text(PASSPHRASE);
    session.press(KeyCode::Enter);
    assert_closed_and_wiped(&session.netui.app);
    assert_eq!(session.status(), ("Connecting to home...", false));
    session.until_action_ends().await;

    assert_eq!(session.status(), ("Connected to home", false));
    assert_eq!(session.iwd.joined(3)(), Some("home"));
    assert_eq!(session.iwd.passphrases(), [(home(), PASSPHRASE.into())]);
    let connect = format!("Connect {}", home());
    let calls = session.iwd.calls();
    assert_eq!(calls.iter().filter(|call| **call == connect).count(), 2);

    // iwd has saved it.
    session.connect("work").await;
    session.connect("home").await;
    assert_eq!(session.status(), ("Connected to home", false));
    assert_eq!(session.iwd.passphrases().len(), 1);
}

#[tokio::test]
async fn escape_refuses_and_keeps_the_connection() {
    let mut session = Session::with_changed_passphrase(TIMEOUTS).await;
    session.connect_until_asked_for_password().await;
    session.type_text(PASSPHRASE);

    session.press(KeyCode::Esc);

    // At once, not only when iwd has answered.
    assert_closed_and_wiped(&session.netui.app);
    assert_eq!(session.status(), ("Canceling...", false));
    session.until_action_ends().await;
    assert_eq!(session.status(), ("Connection to home canceled", false));
    assert!(!session.netui.app.should_quit());
    session.assert_nothing_has_changed();
}

/// Why the prompt must not wait for a second attempt.
#[tokio::test]
async fn after_a_refusal_iwd_tries_the_saved_passphrase_before_it_asks_again() {
    let mut session = Session::with_changed_passphrase(TIMEOUTS).await;
    session.connect_until_asked_for_password().await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    session.fail_with_saved_passphrase().await;
    session.connect_until_asked_for_password().await;
    session.type_text(PASSPHRASE);
    session.press(KeyCode::Enter);
    session.until_action_ends().await;

    assert_eq!(session.status(), ("Connected to home", false));
}

#[tokio::test]
async fn the_prompt_closes_at_the_time_limit() {
    let mut session = Session::with_changed_passphrase(join_within(1000)).await;
    session.connect_until_asked_for_password().await;
    session.type_text(PASSPHRASE);

    // Undoing a profile can come between this and the end of the action.
    session
        .apply_until(|event| matches!(event, BackendEvent::ActionProgress(_)))
        .await;
    assert_closed_and_wiped(&session.netui.app);
    session.until_action_ends().await;

    let message = "Error: timed out: the password for home was not entered within 1 seconds";
    assert_eq!(session.status(), (message, true));
    assert_eq!(session.last_log(), message);
    session.assert_nothing_has_changed();

    // What is typed now goes nowhere.
    session.press(KeyCode::Enter);
    assert!(session.iwd.passphrases().is_empty());
}

#[tokio::test]
async fn typing_and_joining_share_one_time_limit() {
    let limit = Duration::from_millis(1500);
    let mut session = Session::with_changed_passphrase(join_within(1500)).await;
    session.iwd.set_radio(Radio {
        joining: Duration::from_millis(1200),
        ..Radio::default()
    });

    let started = Instant::now();
    session.connect_until_asked_for_password().await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    session.type_text(PASSPHRASE);
    session.press(KeyCode::Enter);
    session.until_action_ends().await;

    let (status, is_error) = session.status();
    assert!(status.contains("no connection to home after"), "{status}");
    assert!(is_error);
    assert!(started.elapsed() < limit + Duration::from_millis(400));
    // Now there was something to stop.
    assert_eq!(session.iwd.station_state(3), "disconnected");
}

#[tokio::test]
async fn the_prompt_closes_if_iwd_stops_waiting() {
    let mut session = Session::with_changed_passphrase(TIMEOUTS).await;
    session.connect_until_asked_for_password().await;
    session.type_text(PASSPHRASE);

    session.iwd.lose(&home());
    session.until_action_ends().await;

    assert_closed_and_wiped(&session.netui.app);
    let (status, is_error) = session.status();
    assert!(
        status.contains("iwd stopped waiting for the password of home"),
        "{status}"
    );
    assert!(is_error);
    session.assert_nothing_has_changed();
}

#[tokio::test]
async fn while_the_prompt_is_open_the_agent_refuses_everything_else() {
    let mut session = Session::with_changed_passphrase(TIMEOUTS).await;
    session.iwd.set_radio(Radio {
        joining: Duration::from_millis(500),
        ..Radio::default()
    });
    session.connect_until_asked_for_password().await;
    session.type_text(PASSPHRASE);

    let refused = async |session: &Session| {
        for path in [home(), network_path(3, "work", "psk")] {
            let answer = session.iwd.ask_agent(&path);
            let answer = tokio::time::timeout(Duration::from_secs(1), answer).await;
            assert_eq!(answer.expect("an answer"), Err(CANCELED.into()), "{path}");
        }
    };
    refused(&session).await;
    // The first question still stands, and nothing else opens a prompt.
    assert!(prompt_is_open(&session.netui.app));
    assert_eq!(session.netui.app.input_buffer(), PASSPHRASE);

    session.press(KeyCode::Enter);
    while session.iwd.passphrases().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    refused(&session).await;
    session.until_action_ends().await;

    assert_eq!(session.status(), ("Connected to home", false));
    assert_eq!(session.iwd.passphrases(), [(home(), PASSPHRASE.into())]);
}

/// Whoever types something wrong has to be able to try again.
#[tokio::test]
async fn a_wrong_new_password_is_asked_for_again() {
    let mut session = Session::with_changed_passphrase(TIMEOUTS).await;

    session.connect_until_asked_for_password().await;
    session.type_text("wrong horse");
    session.press(KeyCode::Enter);
    session.until_action_ends().await;
    let (status, _) = session.status();
    assert!(status.contains("net.connman.iwd.Failed"), "{status}");

    session.connect_until_asked_for_password().await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
}

/// The helper has put the profile into use before iwd asks. [`Session::until_action_ends`] checks
/// that it is not left on trial.
#[tokio::test]
async fn a_prompt_that_is_not_answered_undoes_the_profile() {
    for escape in [true, false] {
        let networks = vec![network("home", "psk", -4000).saved_with("previous horse")];
        let setup = Setup::default();
        let mut session = Session::with_networks(setup, Script::default(), networks).await;
        session.restart_with(join_within(1000));
        session.save("home", EVERYTHING);
        session.fail_with_saved_passphrase().await;

        session.connect_until_asked_for_password().await;
        assert!(session.helper().has_trial());
        session.type_text(PASSPHRASE);
        if escape {
            session.press(KeyCode::Esc);
        }
        session.until_action_ends().await;

        assert_closed_and_wiped(&session.netui.app);
        assert_eq!(session.profile_of("home"), None);
        let (status, is_error) = session.status();
        let expected = match escape {
            true => "Connection to home canceled",
            false => "Error: timed out: the password for home was not entered within 1 seconds",
        };
        assert_eq!((status, is_error), (expected, !escape));
        assert!(session.iwd.passphrases().is_empty());
    }
}

// Without a bus

type Answers = tokio::sync::mpsc::Receiver<crate::secret::Secret>;

/// The running action asks for the password of `home`.
fn asked() -> (Harness, Answers) {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);
    let answers = ask(&mut harness);
    (harness, answers)
}

fn ask(harness: &mut Harness) -> Answers {
    let (answer, answers) = tokio::sync::mpsc::channel(1);
    harness.apply(BackendEvent::AskPassword {
        network: known("home", 80),
        answer,
    });
    answers
}

#[test]
fn the_password_can_be_sent_during_a_scan() {
    let (mut harness, mut answers) = asked();
    harness.apply(BackendEvent::WifiScanStateChanged(true));

    harness.type_text(PASSPHRASE);
    harness.press(KeyCode::Enter);

    assert_eq!(answers.try_recv(), Ok(PASSPHRASE.into()));
    assert_closed_and_wiped(&harness.app);
    // The same action goes on.
    assert_eq!(harness.effects, [connect(known("home", 80), None)]);
}

/// The prompt opens by itself, perhaps just before an impatient second Enter.
#[test]
fn enter_does_not_send_an_empty_password() {
    let (mut harness, mut answers) = asked();

    harness.press(KeyCode::Enter);

    assert!(answers.try_recv().is_err());
    assert!(prompt_is_open(&harness.app));
    assert_eq!(harness.app.status_message(), "The password is empty");
    harness.type_text(PASSPHRASE);
    harness.press(KeyCode::Enter);
    assert_eq!(answers.try_recv(), Ok(PASSPHRASE.into()));
}

#[test]
fn a_question_that_comes_after_escape_is_refused() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.press(KeyCode::Esc);

    let answers = ask(&mut harness);

    assert!(answers.is_closed());
    assert_closed_and_wiped(&harness.app);
    assert_eq!(harness.app.status_message(), "Canceling...");
}

#[test]
fn the_question_takes_the_place_of_the_log() {
    let mut harness = Harness::with_networks(vec![known("home", 80)]);
    harness.press(KeyCode::Enter);
    harness.press(KeyCode::Char('l'));

    let _answers = ask(&mut harness);

    assert!(prompt_is_open(&harness.app));
}
