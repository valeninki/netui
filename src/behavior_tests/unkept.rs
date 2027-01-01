//! A DNS-over-TLS mode that nobody has kept, on a link that networkd does not manage. resolved
//! never undoes it, so netui has to, however it ends. Everything runs on a private bus.
//!
//! Signals and panics end a process, so for them netui runs in another one. See
//! [`netui_in_a_process_of_its_own`].

use std::{
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use rustix::process::{DumpableBehavior, set_dumpable_behavior};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGKILL, SIGTERM},
    low_level::raise,
};
use tokio::runtime::Runtime;

use super::{
    list_networks,
    mock_bus::{
        PrivateBus,
        dns::{Polkit, Setup},
        helper::Script,
    },
    session::{DEFAULTS, STRICT, Session, Settings, TIMEOUTS, listed, soon},
};
use crate::{
    Netui,
    app::InputMode,
    backend::{
        DnsOverTlsMode,
        bus::{Bus, Timeouts},
    },
    event::BackendEvent,
    run_app, terminal,
};

pub const OFF: Settings = Settings {
    dns_over_tls: DnsOverTlsMode::Off,
    ..DEFAULTS
};

/// The mode of a link that nobody has set.
pub const GLOBAL: &str = "opportunistic";
pub const MARKER: &str = "markers/unkept-dot-wlan3";
pub const UNDONE: (&str, bool) = ("Profile undone. Connected to home", false);
const CLEANED_UP: (&str, bool) = (
    "DoT mode of wlan3 undone, because nobody had kept it",
    false,
);

pub fn unmanaged() -> Setup {
    Setup {
        managed: false,
        ..Setup::default()
    }
}

pub fn control_c() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
}

#[zbus::proxy(
    interface = "org.freedesktop.resolve1.Manager",
    default_service = "org.freedesktop.resolve1",
    default_path = "/org/freedesktop/resolve1"
)]
trait Resolved {
    #[zbus(name = "SetLinkDNSOverTLS", allow_interactive_auth)]
    fn set_mode(&self, ifindex: i32, mode: &str) -> zbus::Result<()>;
}

/// Someone other than netui, such as `resolvectl`.
pub async fn someone_sets(bus: &PrivateBus, mode: &str) {
    let connection = bus.connect().await;
    let resolved = ResolvedProxy::new(&connection).await.expect("resolved");
    resolved.set_mode(3, mode).await.expect("an accepted mode");
}

impl Session {
    pub async fn undo(&mut self) {
        self.press(KeyCode::Char('n'));
        self.until_action_ends().await;
    }

    /// As at the start of netui, after [`Session::restart`].
    pub async fn clean_up(&mut self) {
        self.netui.undo_leftovers();
        assert!(self.netui.app.is_busy(), "nothing was left behind");
        self.until_action_ends().await;
    }

    pub fn assert_nothing_is_left(&self) {
        assert_eq!(self.private.read(MARKER), "");
    }
}

// ---------------------------------------------------------------------------
// What undoing goes back to
// ---------------------------------------------------------------------------

#[tokio::test]
async fn undoing_brings_back_the_mode_that_was_there_before() {
    // Kept with `y` in an earlier session.
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.restart();
    session.save("home", OFF);
    session.connect_until_asked("home").await;
    assert_eq!(session.dns.mode_in_use(), "no");
    session.undo().await;
    assert_eq!(session.status(), UNDONE);
    assert_eq!(session.dns.mode_in_use(), "yes");
    session.assert_nothing_is_left();

    // Set with resolvectl.
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    someone_sets(&session.private, "yes").await;
    session.connect_until_asked("home").await;
    session.undo().await;
    assert_eq!(session.status(), UNDONE);
    assert_eq!(session.dns.mode_in_use(), "yes");
    // It is not netui's, so netui does not reset it either.
    session.connect("cafe").await;
    assert_eq!(session.status(), ("Connected to cafe", false));
    assert_eq!(session.dns.mode_in_use(), "yes");

    // The helper does the same on a managed link.
    let mut session = Session::with_home(Setup::default(), Script::default(), STRICT).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.restart();
    session.save("home", OFF);
    session.connect_until_asked("home").await;
    session.undo().await;
    assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
    let is_back = || session.dns.mode_in_use() == "yes";
    soon("the kept mode is back", is_back).await;
}

/// The editor does not offer this mode.
#[tokio::test]
async fn a_mode_that_netui_cannot_set_is_brought_back_too() {
    let setup = Setup {
        global_mode: "no",
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, STRICT).await;
    someone_sets(&session.private, "opportunistic").await;

    session.connect_until_asked("home").await;
    session.undo().await;

    assert_eq!(session.status(), UNDONE);
    assert_eq!(session.dns.mode_in_use(), "opportunistic");
}

/// The mode of one network must not become that of the next because of an undo.
#[tokio::test]
async fn the_mode_of_another_network_is_not_what_was_there_before() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    session.save("cafe", OFF);
    session.connect_and_keep("cafe").await;

    session.connect_until_asked("home").await;
    session.undo().await;

    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    // Nothing is left to reset.
    let calls = session.dns.calls().len();
    session.save("eduroam", DEFAULTS);
    session.connect("eduroam").await;
    assert_eq!(session.dns.calls().len(), calls);
}

/// Otherwise netui would keep what it could not undo.
#[tokio::test]
async fn a_mode_that_could_not_be_undone_is_not_what_was_there_before() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;
    session.dns.set_polkit(Polkit::Denies);
    session.undo().await;
    assert!(session.netui.app.status_is_error());
    assert_eq!(session.dns.mode_in_use(), "no");

    // Refused, so what is left behind stays the same.
    session.save("home", STRICT);
    session.connect("home").await;
    assert_eq!(session.dns.mode_in_use(), "no");
    assert!(session.private.read(MARKER).contains(r#""set":"no""#));

    // Also for a netui that only finds the marker.
    for is_restarted in [false, true] {
        if is_restarted {
            session.dns.set_polkit(Polkit::Allows);
            session.connect_until_asked("home").await;
            session.dns.set_polkit(Polkit::Denies);
            session.undo().await;
            session.restart();
            session.save("home", OFF);
        }
        session.dns.set_polkit(Polkit::Allows);
        session.connect_until_asked("home").await;
        session.undo().await;
        assert_eq!(session.status(), UNDONE);
        assert_eq!(session.dns.mode_in_use(), GLOBAL);
        session.assert_nothing_is_left();
    }
}

// ---------------------------------------------------------------------------
// Quitting
// ---------------------------------------------------------------------------

/// Connects to `home`, runs netui until it quits or `limit` is over, and ends it, all as `main`
/// does it: in a runtime that is gone afterwards. The mocks have another one. Returns what
/// netui says in the end, if it has quit.
fn run_netui(
    session: &mut Session,
    limit: Duration,
    mut keys: impl FnMut() -> Option<Event> + Send,
) -> Option<Option<String>> {
    let network = session.network("home");
    let next = Netui::new(session.netui.actions.bus.clone());
    let mut netui = std::mem::replace(&mut session.netui, next);
    std::thread::scope(|scope| {
        let screen = scope.spawn(move || {
            Runtime::new().expect("a runtime").block_on(async move {
                let effect = netui.app.connect(network, None);
                netui.run(effect);
                let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("terminal");
                let quit = run_app(&mut terminal, &mut netui, || Ok(keys()));
                let quit = tokio::time::timeout(limit, quit).await;
                quit.ok().map(|result| result.expect("a working terminal"))
            })
        });
        screen.join().expect("netui")
    })
}

/// Returns `event` once, some time after `is_true` was true for the first time.
fn once(
    event: Event,
    delay: Duration,
    is_true: impl Fn() -> bool,
) -> impl FnMut() -> Option<Event> {
    let mut since = None;
    let mut event = Some(event);
    move || {
        if since.is_none() && is_true() {
            since = Some(Instant::now());
        }
        since
            .is_some_and(|since: Instant| since.elapsed() >= delay)
            .then(|| event.take())
            .flatten()
    }
}

const LONG: Duration = Duration::from_secs(8);

/// Nothing is undone or given up only because the time is over.
pub const PATIENT: Timeouts = Timeouts {
    authorize: Duration::from_secs(60),
    keep: Duration::from_secs(60),
    ..TIMEOUTS
};

/// Its mode for `home` is Off.
pub async fn patient_session(setup: Setup, script: impl Into<Option<Script>>) -> Session {
    let mut session = Session::start(setup, script).await;
    session.restart_with(PATIENT);
    session.save("home", OFF);
    session
}

#[test]
fn quitting_undoes_the_mode_first() {
    let mocks = Runtime::new().expect("a runtime");
    // While the mode is checked, and with the question open.
    for delay in [Duration::ZERO, Duration::from_millis(700)] {
        let mut session = mocks.block_on(patient_session(unmanaged(), None));
        let state = session.dns.probe();
        let keys = once(control_c(), delay, move || state.mode_in_use() == "no");

        let last_words = run_netui(&mut session, LONG, keys).expect("netui quits");

        assert_eq!(session.dns.mode_in_use(), GLOBAL);
        assert_eq!(session.dns.calls(), [r#"resolved "no""#, r#"resolved """#]);
        assert_eq!(last_words, None);
        session.assert_nothing_is_left();
    }

    // On a managed link, the helper does it.
    let mut session = mocks.block_on(patient_session(Setup::default(), Script::default()));
    let state = session.dns.probe();
    let delay = Duration::from_millis(700);
    let keys = once(control_c(), delay, move || state.mode_in_use() == "no");
    run_netui(&mut session, LONG, keys).expect("netui quits");
    let is_back = || session.dns.mode_in_use() == GLOBAL;
    mocks.block_on(soon("the helper undoes it", is_back));
}

/// DHCP is slow, so netui still waits for a DNS server to tell whether the mode has an effect.
#[test]
fn q_while_the_mode_is_checked_undoes_it_too() {
    let mocks = Runtime::new().expect("a runtime");
    let setup = Setup {
        servers_after: None,
        ..unmanaged()
    };
    let mut session = mocks.block_on(patient_session(setup, None));
    let state = session.dns.probe();
    let q = Event::Key(KeyEvent::from(KeyCode::Char('q')));
    let keys = once(q, Duration::from_millis(300), move || {
        state.mode_in_use() == "no"
    });

    let last_words = run_netui(&mut session, LONG, keys).expect("netui quits");

    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(last_words, None);
}

#[tokio::test]
async fn an_answer_just_before_quitting_still_counts() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;

    session.press(KeyCode::Char('y'));
    session.netui.handle_terminal_event(control_c());
    session.until_action_ends().await;

    assert!(session.netui.app.should_quit());
    assert_eq!(session.netui.app.take_last_words(), None);
    assert_eq!(session.dns.mode_in_use(), "no");
    session.assert_nothing_is_left();
}

#[tokio::test]
async fn netui_does_not_wait_if_there_is_nothing_to_undo() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_and_keep("home").await;
    session.netui.handle_terminal_event(control_c());
    assert!(session.netui.app.should_quit());

    // The mode is not set yet, and must not be set any more.
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.start_connection("home");
    session.netui.handle_terminal_event(control_c());
    assert!(session.netui.app.should_quit());
    session.until_action_ends().await;
    assert!(session.dns.calls().is_empty());
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[tokio::test]
async fn a_failed_undo_is_told_after_quitting() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;
    session.dns.set_polkit(Polkit::Denies);

    session.netui.handle_terminal_event(control_c());
    assert!(!session.netui.app.should_quit());
    session.until_action_ends().await;

    assert!(session.netui.app.should_quit());
    let last_words = session.netui.app.take_last_words().expect("a problem");
    assert!(
        last_words.contains("Not confirmed that the profile was undone"),
        "{last_words}"
    );
    // The next one has more luck.
    session.dns.set_polkit(Polkit::Allows);
    session.restart();
    session.clean_up().await;
    assert_eq!(session.status(), CLEANED_UP);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[test]
fn a_second_control_c_quits_without_waiting_for_a_password() {
    let mocks = Runtime::new().expect("a runtime");
    let mut session = mocks.block_on(patient_session(unmanaged(), None));
    let (state, calls) = (session.dns.probe(), session.dns.probe());
    let mut first = once(control_c(), Duration::from_millis(700), move || {
        let is_set = state.mode_in_use() == "no";
        if is_set {
            state.set_polkit(Polkit::Waits);
        }
        is_set
    });
    let mut second = once(control_c(), Duration::from_millis(200), move || {
        calls.calls().len() == 2
    });

    let quit = run_netui(&mut session, LONG, move || first().or_else(&mut second));

    let last_words = quit.expect("netui quits").expect("a warning");
    assert_eq!(
        last_words,
        "The DoT mode of wlan3 was not undone. The next start of netui tries again"
    );
    session.dns.set_polkit(Polkit::Allows);
    mocks.block_on(async {
        session.restart();
        session.clean_up().await;
    });
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

// ---------------------------------------------------------------------------
// Canceling, and passwords that come late
// ---------------------------------------------------------------------------

/// So that netui looks for a while who manages the link, after joining.
fn write_file_for_another_network(session: &Session) {
    let text = "[Match]\nSSID=other\n";
    session.private.write("etc/20-other.network", text);
}

#[tokio::test]
async fn escape_before_the_mode_is_sent_means_that_it_is_never_sent() {
    let canceled = ("Connection to home canceled", false);

    let mut session = Session::start(unmanaged(), None).await;
    session.restart_with(Timeouts {
        call: Duration::from_secs(5),
        ..TIMEOUTS
    });
    session.save("home", STRICT);
    write_file_for_another_network(&session);
    session.start_connection("home");
    soon("joined", || session.is_connected()).await;
    let pressed = Instant::now();
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    // netui does not go on looking until the limit.
    assert!(pressed.elapsed() < Duration::from_secs(3));
    assert_eq!(session.status(), canceled);
    // The network would be without Strict.
    assert!(!session.is_connected());
    session.assert_no_more_events().await;
    assert!(session.dns.calls().is_empty());
    session.assert_nothing_is_left();

    // resolved is slow, so netui still reads the mode that is there.
    let setup = Setup {
        resolved_runs: false,
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, STRICT).await;
    let _resolved = session
        .private
        .serve_silence("org.freedesktop.resolve1")
        .await;
    session.start_connection("home");
    session
        .apply_until(|event| {
            matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("DoT pending"))
        })
        .await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    assert_eq!(session.status(), canceled);
    assert!(!session.is_connected());
    session.assert_nothing_is_left();
}

/// It was kept, so there is nothing to undo, but the network would be without it.
#[tokio::test]
async fn escape_before_a_kept_mode_is_sent_again_does_the_same() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    session.connect_and_keep("home").await;
    session.connect("cafe").await;
    let calls = session.dns.calls();
    write_file_for_another_network(&session);

    session.start_connection("home");
    soon("joined", || {
        session.is_connected() && session.iwd.joined(3)() == Some("home")
    })
    .await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    let canceled = ("Connection to home canceled", false);
    assert_eq!(session.status(), canceled);
    assert!(!session.is_connected());
    assert_eq!(session.dns.calls(), calls);
}

/// Checks the mock: the tests below rely on a password having an effect.
#[tokio::test]
async fn a_password_in_time_sets_the_mode() {
    let setup = Setup {
        polkit: Polkit::Waits,
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, OFF).await;
    session.start_connection("home");
    soon("polkit asks", || session.dns.calls().len() == 1).await;

    assert_eq!(session.dns.type_password().await, 1);

    session.until_asked().await;
    assert_eq!(session.dns.mode_in_use(), "no");
}

#[tokio::test]
async fn a_password_after_the_time_limit_changes_nothing() {
    // Whether the user waits or cancels, netui waits until the limit.
    for is_canceled in [false, true] {
        let setup = Setup {
            polkit: Polkit::Waits,
            ..unmanaged()
        };
        let mut session = Session::with_home(setup, None, OFF).await;
        session.start_connection("home");
        soon("polkit asks", || session.dns.calls().len() == 1).await;
        if is_canceled {
            session.press(KeyCode::Esc);
        }
        session.until_action_ends().await;
        let shown = "Error: DoT not confirmed: timed out: systemd-resolved did not answer. \
                     Connected to home";
        assert_eq!(session.status(), (shown, true));

        assert_eq!(session.dns.type_password().await, 0);

        assert_eq!(session.dns.mode_in_use(), GLOBAL);
        assert_eq!(session.dns.calls().len(), 1);
    }
}

/// The link looks the same with and without the mode then.
#[tokio::test]
async fn nobody_is_asked_again_if_the_global_mode_is_the_same() {
    let setup = Setup {
        polkit: Polkit::Waits,
        global_mode: "no",
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, OFF).await;

    session.connect("home").await;

    assert!(session.netui.app.status_is_error());
    assert_eq!(session.dns.calls().len(), 1);
}

/// The question may be answered at the very moment when netui takes it back.
#[tokio::test]
async fn a_mode_that_is_set_just_after_the_time_limit_is_undone() {
    let setup = Setup {
        polkit: Polkit::Waits,
        ..unmanaged()
    };
    let mut session = Session::start(setup, None).await;
    session.restart_with(Timeouts {
        settle: Duration::from_secs(1),
        ..TIMEOUTS
    });
    session.save("home", OFF);
    session.start_connection("home");
    soon("polkit asks", || session.dns.calls().len() == 1).await;
    tokio::time::sleep(TIMEOUTS.authorize + Duration::from_millis(200)).await;
    session.dns.set_polkit(Polkit::Allows);
    someone_sets(&session.private, "no").await;
    session.until_action_ends().await;

    assert!(session.netui.app.status_is_error());
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

// ---------------------------------------------------------------------------
// Signals, panics and kills
// ---------------------------------------------------------------------------

/// How the netui in the other process ends once it asks about the mode.
const END: &str = "NETUI_TEST_END";
const BUS: &str = "NETUI_TEST_BUS";
const DIRECTORY: &str = "NETUI_TEST_DIRECTORY";

/// Not a test. The tests below start this one in another process, because that is what signals
/// and panics end. It uses the mocks of the test that has started it.
#[test]
#[ignore = "part of other tests"]
fn netui_in_a_process_of_its_own() {
    let Ok(end) = std::env::var(END) else {
        return;
    };
    let address = std::env::var(BUS).expect("the private bus");
    let directory = std::env::var(DIRECTORY).expect("the directory of the test");
    let bus = Bus::at(&address, directory.into(), PATIENT);

    // As in `main`. Undoing a mode has to work in a process that is not dumpable.
    set_dumpable_behavior(DumpableBehavior::NotDumpable).expect("no core dumps");
    let mut netui = Netui::new(bus.clone());
    let unkept = netui.actions.unkept.clone();
    terminal::handle_panics_and_signals(move || unkept.undo_at_once(&bus)).expect("handlers");
    Runtime::new().expect("a runtime").block_on(async {
        let networks = listed(&netui.actions.bus).await;
        list_networks(&mut netui.app, networks.clone());
        // Its mode is Off without a saved profile.
        let eduroam = networks.into_iter().find(|row| row.ssid == "eduroam");
        let effect = netui.app.connect(eduroam.expect("eduroam"), None);
        netui.run(effect);
        while !matches!(netui.app.input_mode(), InputMode::Keep { .. }) {
            let event = netui.recv_backend_event().await.expect("an event");
            netui.apply_backend_event(event);
        }
        println!("asked");
        match end.as_str() {
            "panic" => {
                // Tokio catches it, as for every task of netui.
                let _ = tokio::spawn(async { panic!("a test panic") }).await;
            }
            "wait" => {}
            signal => raise(signal.parse().expect("a signal")).expect("a signal"),
        }
        std::future::pending::<()>().await;
    });
}

pub fn start_netui(session: &Session, end: &str) -> Child {
    let (address, directory) = session.private.location();
    let name = "behavior_tests::unkept::netui_in_a_process_of_its_own";
    Command::new(std::env::current_exe().expect("the test program"))
        .args([name, "--exact", "--ignored", "--nocapture"])
        .env(END, end)
        .env(BUS, address)
        .env(DIRECTORY, directory)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("another netui")
}

/// How it ended, and what it said.
pub async fn wait_for(mut netui: Child) -> (ExitStatus, String) {
    let started = Instant::now();
    while netui.try_wait().expect("a child").is_none() {
        if started.elapsed() > Duration::from_secs(10) {
            let _ = netui.kill();
            panic!("netui did not end");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let output = netui.wait_with_output().expect("output");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status, text)
}

/// Another netui is asking about the mode of eduroam.
async fn start_asking(session: &Session) -> Child {
    let netui = start_netui(session, "wait");
    soon_or_later("the mode is set", || session.dns.mode_in_use() == "no").await;
    // Until it asks, and has nothing else to do.
    tokio::time::sleep(TIMEOUTS.settle * 3).await;
    netui
}

/// Like [`soon`], for another process, which takes longer.
pub async fn soon_or_later(expected: &str, is_true: impl Fn() -> bool) {
    let started = Instant::now();
    while !is_true() {
        assert!(started.elapsed() < Duration::from_secs(10), "{expected}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_signal_or_a_panic_undoes_the_mode_first() {
    use std::os::unix::process::ExitStatusExt;

    let signals = [SIGTERM, SIGHUP, SIGINT].map(|signal| (signal.to_string(), Some(signal)));
    for (end, signal) in signals.into_iter().chain([("panic".into(), None)]) {
        let session = Session::start(unmanaged(), None).await;

        let (status, said) = wait_for(start_netui(&session, &end)).await;

        assert_eq!(session.dns.calls(), [r#"resolved "no""#, r#"resolved """#]);
        assert_eq!(session.dns.mode_in_use(), GLOBAL, "{said}");
        session.assert_nothing_is_left();
        assert!(!said.contains("netui: "), "{said}");
        // As without a handler.
        assert_eq!(status.signal(), signal);
        if signal.is_none() {
            assert_eq!(status.code(), Some(101));
            assert!(said.contains("a test panic"), "{said}");
        }
    }
}

/// Someone may be gone who could type the password. The signal still has to end netui.
#[tokio::test]
async fn a_signal_does_not_wait_long_for_a_password() {
    let mut session = Session::start(unmanaged(), None).await;
    let state = session.dns.probe();
    let netui = start_netui(&session, &SIGTERM.to_string());
    soon_or_later("the mode is set", || state.mode_in_use() == "no").await;
    session.dns.set_polkit(Polkit::Waits);

    let (_, said) = wait_for(netui).await;

    let warning = "netui: Not confirmed that the DoT mode of wlan3 was undone: timed out: \
                   systemd-resolved did not answer. The next start of netui tries again";
    assert!(said.contains(warning), "{said}");
    session.dns.set_polkit(Polkit::Allows);
    session.restart();
    session.clean_up().await;
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[tokio::test]
async fn the_next_netui_undoes_the_mode_of_one_that_was_killed() {
    let mut session = Session::start(unmanaged(), None).await;
    let (status, _) = wait_for(start_netui(&session, &SIGKILL.to_string())).await;
    assert!(!status.success());
    assert_eq!(session.dns.mode_in_use(), "no");

    session.clean_up().await;

    assert_eq!(session.status(), CLEANED_UP);
    assert_eq!(session.last_log(), CLEANED_UP.0);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    session.assert_nothing_is_left();
    // Only once.
    session.restart();
    session.netui.undo_leftovers();
    assert!(!session.netui.app.is_busy());
}

/// Back to the mode before, as when netui does it itself.
#[tokio::test]
async fn cleaning_up_brings_back_the_mode_that_was_there_before() {
    let mut session = Session::start(unmanaged(), None).await;
    someone_sets(&session.private, "yes").await;
    wait_for(start_netui(&session, &SIGKILL.to_string())).await;
    assert_eq!(session.dns.mode_in_use(), "no");

    session.clean_up().await;

    assert_eq!(session.dns.mode_in_use(), "yes");
}

#[tokio::test]
async fn the_mode_of_a_netui_that_is_still_running_is_left_alone() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    let mut other = start_asking(&session).await;

    session.netui.undo_leftovers();
    assert!(!session.netui.app.is_busy());
    // Two of them could not know what to go back to.
    session.connect("home").await;
    let shown = "Error: DoT not set to strict: backend operation is not available: another netui \
                 has a mode on trial on wlan3. Connected to home";
    assert_eq!(session.status(), (shown, true));
    assert_eq!(session.dns.mode_in_use(), "no");

    other.kill().expect("a running netui");
    wait_for(other).await;
    session.clean_up().await;
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[tokio::test]
async fn what_has_changed_since_a_crash_is_left_alone() {
    // Someone has chosen another mode.
    let mut session = Session::start(unmanaged(), None).await;
    wait_for(start_netui(&session, &SIGKILL.to_string())).await;
    someone_sets(&session.private, "yes").await;
    session.clean_up().await;
    let gone = "DoT mode of wlan3 was not kept, but is not in use any more";
    assert_eq!(session.status(), (gone, false));
    assert_eq!(session.dns.mode_in_use(), "yes");
    session.assert_nothing_is_left();

    // The adapter was plugged in again. resolved knows nothing about it.
    let mut session = Session::start(unmanaged(), None).await;
    wait_for(start_netui(&session, &SIGKILL.to_string())).await;
    session.private.write("net/wlan3/ifindex", "4\n");
    let calls = session.dns.calls().len();
    session.clean_up().await;
    assert_eq!(session.status(), (gone, false));
    assert_eq!(session.dns.calls().len(), calls);
}

#[tokio::test]
async fn cleaning_up_can_fail_or_be_canceled_and_is_tried_again() {
    let mut session = Session::start(unmanaged(), None).await;
    wait_for(start_netui(&session, &SIGKILL.to_string())).await;

    session.dns.set_polkit(Polkit::Denies);
    session.clean_up().await;
    let shown = "Error: DoT mode of wlan3 not undone, although nobody had kept it: authorization \
                 denied or polkit not running. The next start of netui tries again";
    assert_eq!(session.status(), (shown, true));

    session.dns.set_polkit(Polkit::Waits);
    session.restart();
    session.netui.undo_leftovers();
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    assert!(session.netui.app.status_message().contains("canceled"));
    assert!(session.netui.app.status_is_error());

    session.dns.set_polkit(Polkit::Allows);
    session.restart();
    session.clean_up().await;
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

/// A password that comes later sets a mode that nobody has kept.
#[tokio::test]
async fn an_unanswered_question_leaves_a_marker() {
    let setup = Setup {
        polkit: Polkit::Waits,
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, OFF).await;
    session.connect("home").await;
    assert!(session.netui.app.status_is_error());
    session.dns.set_polkit(Polkit::Allows);
    someone_sets(&session.private, "no").await;

    session.restart();
    session.clean_up().await;

    assert_eq!(session.status(), CLEANED_UP);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

/// A mode that was kept must never be undone because of an old marker.
#[tokio::test]
async fn a_marker_is_gone_once_another_mode_counts() {
    let mut session = Session::start(unmanaged(), None).await;
    session.save("home", OFF);
    session.save("cafe", OFF);
    session.connect_and_keep("home").await;
    session.connect_until_asked("cafe").await;
    session.dns.set_polkit(Polkit::Denies);
    session.undo().await;
    assert_ne!(session.private.read(MARKER), "");

    // The mode is the same, but this network has it for good.
    session.dns.set_polkit(Polkit::Allows);
    session.connect("home").await;

    assert_eq!(session.dns.mode_in_use(), "no");
    session.assert_nothing_is_left();
}

#[tokio::test]
async fn a_damaged_marker_changes_nothing() {
    for text in [
        "",
        "\n",
        "no",
        "{}\n",
        r#"{"ifindex":3,"set":"no"}"#,
        r#"{"ifindex":3,"set":"no","before":"","original":""}"#,
        r#"{"ifindex":3,"set":"no","before":"maybe","original":"","ssid":[104]}"#,
        r#"{"ifindex":"3","set":"no","before":"","original":"","ssid":[104]}"#,
        r#"{"ifindex":3,"set":"no","bef"#,
    ] {
        let mut session = Session::with_home(unmanaged(), None, OFF).await;
        session.private.write(MARKER, text);
        someone_sets(&session.private, "no").await;

        session.netui.undo_leftovers();

        assert!(!session.netui.app.is_busy(), "{text}");
        assert_eq!(session.dns.mode_in_use(), "no");
    }
}

/// The question says so, because it is a reason to answer it.
#[tokio::test]
async fn netui_says_so_if_it_cannot_leave_a_marker() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.private.write("markers", "not a directory");

    let question = session.connect_until_asked("home").await;
    let [doubt] = &question.doubts[..] else {
        panic!("{:?}", question.doubts);
    };
    let expected = "If netui is killed now, the DoT mode stays: ";
    assert!(doubt.starts_with(expected), "{doubt}");

    // It is no longer true once the question is answered. What follows from it is in the log.
    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;
    let kept = "Connected to home, DoT off kept on wlan3";
    assert_eq!(session.status(), (kept, false));
    let warning = "[DNS] After a restart, netui will not reset the DoT mode of wlan3 for other \
                   networks: ";
    assert!(
        session
            .netui
            .app
            .logs()
            .any(|entry| entry.starts_with(warning))
    );
}
