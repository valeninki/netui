//! Setting DNS-over-TLS after connecting: which service is asked, when netui believes it, and
//! what the footer and the log say. Everything runs on a private bus.

use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::{Terminal, backend::TestBackend};

use super::{
    list_networks,
    mock_bus::{
        PrivateBus,
        dns::{MockDns, Polkit, RunningDns, Setup},
        iwd::{MockIwd, RunningIwd, network, station},
    },
};
use crate::{
    app::{App, BackendEvent},
    backend::{
        WifiBackend, WifiNetwork,
        bus::{Bus, Timeouts},
        detect_wifi_backend,
    },
    handle_terminal_event, render, start_connection, start_disconnection,
};

const TIMEOUTS: Timeouts = Timeouts {
    call: Duration::from_millis(500),
    join: Duration::from_secs(5),
    authorize: Duration::from_millis(500),
    cancel: Duration::from_millis(500),
    settle: Duration::from_millis(200),
};

struct Session {
    app: App,
    dns: RunningDns,
    networks: Vec<WifiNetwork>,
    _iwd: RunningIwd,
    /// Dropped last.
    _private: PrivateBus,
}

impl Session {
    /// `home`, `cafe` and `eduroam` are in range, and saved.
    async fn start(setup: Setup) -> Self {
        let private = PrivateBus::start();
        let networks = ["home", "cafe", "eduroam"].map(|ssid| network(ssid, "psk", -4000).known());
        let iwd = MockIwd::start(&private, vec![station(3, networks.into())], Vec::new()).await;
        let dns = MockDns::start(&private, setup).await;
        let bus = private.bus(TIMEOUTS);
        let mut app = App::new(bus.clone());
        let networks = listed(&bus).await;
        list_networks(&mut app, networks.clone());
        Self {
            app,
            dns,
            networks,
            _iwd: iwd,
            _private: private,
        }
    }

    /// With the mode Strict chosen for `home`.
    async fn with_strict_home(setup: Setup) -> Self {
        let mut session = Self::start(setup).await;
        while session
            .app
            .begin_config_edit()
            .expect("a row")
            .display_name()
            != "home"
        {
            session.press(KeyCode::Esc);
            session.press(KeyCode::Down);
        }
        for key in [
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Right,
            KeyCode::Right,
            KeyCode::Enter,
        ] {
            session.press(key);
        }
        session
    }

    fn press(&mut self, code: KeyCode) {
        handle_terminal_event(&mut self.app, Event::Key(KeyEvent::from(code)));
    }

    fn network(&self, ssid: &str) -> WifiNetwork {
        let mut networks = self.networks.iter();
        networks.find(|row| row.ssid == ssid).expect("row").clone()
    }

    async fn apply_until(&mut self, done: impl Fn(&BackendEvent) -> bool) {
        loop {
            let event =
                tokio::time::timeout(Duration::from_secs(10), self.app.recv_backend_event())
                    .await
                    .expect("no such event")
                    .expect("event");
            let is_done = done(&event);
            self.app.apply_backend_event(event);
            if is_done {
                return;
            }
        }
    }

    async fn until_action_ends(&mut self) {
        self.apply_until(|event| matches!(event, BackendEvent::ActionCompleted(_)))
            .await;
    }

    /// Also waits for the DNS policy, if it is said to be pending.
    async fn until_settled(&mut self) {
        self.until_action_ends().await;
        if self.app.status_message().starts_with("DoT pending") {
            self.apply_until(|event| matches!(event, BackendEvent::DnsOverTlsSet { .. }))
                .await;
        }
    }

    async fn connect(&mut self, ssid: &str) {
        let network = self.network(ssid);
        start_connection(&mut self.app, network, String::new());
        self.until_settled().await;
    }

    async fn disconnect(&mut self, ssid: &str) {
        let network = self.network(ssid);
        start_disconnection(&mut self.app, network);
        self.until_settled().await;
    }

    fn status(&self) -> (&str, bool) {
        (self.app.status_message(), self.app.status_is_error())
    }

    fn last_log(&self) -> &str {
        self.app.logs().last().expect("a log entry")
    }

    fn footer(&mut self, width: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, 10)).expect("test terminal");
        terminal
            .draw(|frame| render(frame, &mut self.app))
            .expect("draw");
        let screen = terminal.backend().to_string();
        screen.lines().nth(8).expect("footer").to_owned()
    }
}

async fn listed(bus: &Bus) -> Vec<WifiNetwork> {
    detect_wifi_backend(bus, bus.timeouts.call)
        .await
        .unwrap()
        .expect("a running backend")
        .get_networks()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_managed_link_is_set_through_networkd() {
    let mut session = Session::with_strict_home(Setup::default()).await;

    session.connect("home").await;

    // Refused by resolved, before it asks for authorization.
    assert_eq!(
        session.dns.calls(),
        [r#"resolved "yes""#, r#"networkd "yes""#]
    );
    assert_eq!(session.dns.mode_in_use(), "yes");
    let applied = "Connected to home, DoT set to strict on wlan3";
    assert_eq!(session.status(), (applied, false));
    assert_eq!(session.last_log(), format!("[DNS] {applied}"));
}

#[tokio::test]
async fn an_unmanaged_link_is_set_through_resolved() {
    let mut session = Session::with_strict_home(Setup {
        managed: false,
        ..Setup::default()
    })
    .await;

    session.connect("home").await;

    assert_eq!(session.dns.calls(), [r#"resolved "yes""#]);
    assert_eq!(session.dns.mode_in_use(), "yes");
    assert!(!session.app.status_is_error());
}

#[tokio::test]
async fn nothing_is_sent_without_a_chosen_mode() {
    let mut session = Session::start(Setup::default()).await;

    session.connect("home").await;
    assert_eq!(session.status(), ("Connected to home", false));
    session.disconnect("home").await;
    assert_eq!(session.status(), ("Disconnected from home", false));
    // eduroam as well: netui has set nothing that has to be undone.
    session.connect("home").await;
    session.disconnect("eduroam").await;

    assert!(session.dns.calls().is_empty());
}

#[tokio::test]
async fn a_failure_is_shown_and_never_looks_like_success() {
    let failures = [
        (
            Setup {
                polkit: Polkit::Denies,
                ..Setup::default()
            },
            "DoT not set to strict: authorization denied or polkit not running",
        ),
        (
            Setup {
                polkit: Polkit::Denies,
                managed: false,
                ..Setup::default()
            },
            "DoT not set to strict: authorization denied or polkit not running",
        ),
        (
            Setup {
                polkit: Polkit::HasNoAgent,
                ..Setup::default()
            },
            "DoT not set to strict: authorization needed, but no polkit agent is running",
        ),
        (
            Setup {
                polkit: Polkit::Waits,
                ..Setup::default()
            },
            "DoT not confirmed: timed out: systemd-networkd did not answer",
        ),
        (
            Setup {
                networkd_runs: false,
                ..Setup::default()
            },
            "DoT not set to strict: systemd-networkd is unavailable",
        ),
        (
            Setup {
                resolved_runs: false,
                ..Setup::default()
            },
            "DoT not set to strict: systemd-resolved is unavailable",
        ),
        // Accepted, and still not in use.
        (
            Setup {
                handover: None,
                ..Setup::default()
            },
            "DoT not set to strict: systemd-resolved uses the mode \"opportunistic\" instead",
        ),
    ];

    for (setup, reason) in failures {
        let mut session = Session::with_strict_home(setup).await;
        let home = session.network("home");
        start_connection(&mut session.app, home, String::new());

        session.until_action_ends().await;
        assert_eq!(session.status(), ("DoT pending. Connected to home", false));
        session
            .apply_until(|event| matches!(event, BackendEvent::DnsOverTlsSet { .. }))
            .await;

        let shown = format!("{reason}. Connected to home");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.last_log(), format!("[DNS] Error: {shown}"));
        for entry in session.app.logs() {
            assert!(!entry.contains("DoT set to"), "{entry}");
            assert!(!entry.starts_with("Connected"), "{entry}");
        }
        // A narrow footer has room for the beginning only.
        let footer = session.footer(80);
        assert!(footer.contains("DoT not "), "{footer}");
        assert!(!footer.contains("Connected"), "{footer}");
        assert_ne!(session.dns.mode_in_use(), "yes");
    }
}

#[tokio::test]
async fn a_mode_that_networkd_discards_is_set_again() {
    let mut session = Session::with_strict_home(Setup {
        managed: false,
        takeover: Some(Duration::from_millis(100)),
        ..Setup::default()
    })
    .await;

    session.connect("home").await;

    assert_eq!(
        session.dns.calls(),
        [
            r#"resolved "yes""#,
            r#"resolved "yes""#,
            r#"networkd "yes""#
        ]
    );
    assert_eq!(session.dns.mode_in_use(), "yes");
    assert!(!session.app.status_is_error());
}

#[tokio::test]
async fn the_mode_of_one_network_does_not_stay_for_the_next() {
    let mut session = Session::start(Setup::default()).await;

    session.connect("eduroam").await;
    let off = "Connected to eduroam, DoT turned off on wlan3";
    assert_eq!(session.status(), (off, false));
    session.connect("cafe").await;
    let reset = "Connected to cafe, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    session.connect("home").await;
    assert_eq!(session.status(), ("Connected to home", false));

    assert_eq!(
        session.dns.calls(),
        [
            r#"resolved "no""#,
            r#"networkd "no""#,
            r#"resolved """#,
            r#"networkd """#,
        ]
    );
}

#[tokio::test]
async fn leaving_eduroam_resets_the_mode() {
    let mut session = Session::start(Setup::default()).await;
    session.connect("eduroam").await;

    session.dns.set_polkit(Polkit::Denies);
    session.disconnect("eduroam").await;
    let failed = "DoT not reset to default: authorization denied or polkit not running. \
                  Disconnected from eduroam";
    assert_eq!(session.status(), (failed, true));

    // It is still off, so the next connection tries again.
    session.dns.set_polkit(Polkit::Allows);
    session.connect("cafe").await;
    let reset = "Connected to cafe, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
}

#[tokio::test]
async fn a_refused_mode_is_not_reset_but_an_unanswered_one_is() {
    for (polkit, is_reset) in [(Polkit::Denies, false), (Polkit::Waits, true)] {
        let mut session = Session::with_strict_home(Setup {
            polkit,
            ..Setup::default()
        })
        .await;
        session.connect("home").await;
        assert!(session.app.status_is_error());
        let before = session.dns.calls().len();

        session.dns.set_polkit(Polkit::Allows);
        session.connect("cafe").await;

        // Someone can still allow what netui has stopped waiting for.
        assert_eq!(session.dns.calls().len() > before, is_reset);
        assert!(!session.app.status_is_error());
    }
}

#[tokio::test]
async fn a_new_connection_does_not_wait_for_the_mode_of_the_last_one() {
    let mut session = Session::with_strict_home(Setup {
        polkit: Polkit::Waits,
        ..Setup::default()
    })
    .await;
    let home = session.network("home");
    start_connection(&mut session.app, home, String::new());
    session.until_action_ends().await;
    while session.dns.calls().len() < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    session.dns.set_polkit(Polkit::Allows);
    session.connect("cafe").await;

    let reset = "Connected to cafe, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    let stopped = "[DNS] Stopped waiting for DoT because of a new action";
    assert!(session.app.logs().any(|entry| entry == stopped));
}

#[test]
fn only_a_failure_replaces_a_newer_status() {
    let mut app = App::new(Bus::default());
    let ended = |result| BackendEvent::DnsOverTlsSet {
        pending: "DoT pending. Connected to home".into(),
        result,
    };

    app.toggle_show_ipv6();
    app.apply_backend_event(ended(Ok("Connected to home, DoT set to strict".into())));
    assert_eq!(app.status_message(), "IPv6 display: enabled");
    app.apply_backend_event(ended(Err("DoT not set to strict".into())));

    assert_eq!(app.status_message(), "DoT not set to strict");
    assert!(app.status_is_error());
    assert_eq!(
        app.logs().collect::<Vec<_>>(),
        [
            "[DNS] Connected to home, DoT set to strict",
            "[DNS] Error: DoT not set to strict",
        ]
    );
}
