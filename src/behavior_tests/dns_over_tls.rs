//! Setting DNS-over-TLS after connecting: which service is asked, when netui believes it, and
//! what the footer and the log say. Everything runs on a private bus.

use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::{Terminal, backend::TestBackend};

use super::{
    list_networks,
    mock_bus::{
        PrivateBus,
        dns::{IFINDEX, MockDns, Polkit, RunningDns, Setup},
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
        let keys = [KeyCode::Down, KeyCode::Down, KeyCode::Right, KeyCode::Right];
        Self::with_home(setup, &keys).await
    }

    /// With the profile of `home` changed by `keys` and saved.
    async fn with_home(setup: Setup, keys: &[KeyCode]) -> Self {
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
        for key in keys {
            session.press(*key);
        }
        session.press(KeyCode::Enter);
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
            self.until_policy_ends().await;
        }
    }

    async fn until_policy_ends(&mut self) {
        self.apply_until(|event| matches!(event, BackendEvent::DnsOverTlsSet { .. }))
            .await;
        // What netui must never get wrong, whatever a test is about.
        if self.app.status_message().contains("DoT set to strict") {
            assert!(!self.dns.sends_plain_queries());
        }
    }

    async fn until_warned(&mut self) {
        self.apply_until(|event| matches!(event, BackendEvent::DnsWarning(_)))
            .await;
    }

    /// Longer than any check of the mocks takes.
    async fn assert_no_more_events(&mut self) {
        let next = self.app.recv_backend_event();
        let next = tokio::time::timeout(Duration::from_secs(1), next).await;
        assert!(next.is_err());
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
        [
            r#"resolved "yes""#,
            r#"networkd "yes""#,
            // Or resolved would go on with plain DNS.
            "resolved reset"
        ]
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
        session.until_policy_ends().await;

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

/// The mode is in use, so only what else netui checks can keep it from saying "set".
async fn assert_unconfirmed(setup: Setup, reason: &str) {
    let mut session = Session::with_strict_home(setup).await;

    session.connect("home").await;

    assert_eq!(session.dns.mode_in_use(), "yes");
    assert!(session.dns.sends_plain_queries(), "{reason}");
    let shown = format!("DoT not confirmed: {reason}. Connected to home");
    assert_eq!(session.status(), (shown.as_str(), true));
    for entry in session.app.logs() {
        assert!(!entry.contains("DoT set to"), "{entry}");
    }
    let footer = session.footer(80);
    assert!(footer.contains("DoT not confirmed: "), "{footer}");
}

#[tokio::test]
async fn strict_is_not_confirmed_if_resolved_may_go_on_with_plain_dns() {
    let refusals = [
        (Polkit::Denies, "authorization denied or polkit not running"),
        (
            Polkit::HasNoAgent,
            "authorization needed, but no polkit agent is running",
        ),
        (Polkit::Waits, "timed out: systemd-resolved did not answer"),
    ];

    for (reset_polkit, reason) in refusals {
        let setup = Setup {
            reset_polkit,
            ..Setup::default()
        };
        assert_unconfirmed(setup, &format!("queries may stay unencrypted, {reason}")).await;
    }
}

#[tokio::test]
async fn strict_is_not_confirmed_if_lookups_can_go_elsewhere() {
    const GLOBAL: &str = "lookups can use global DNS servers, with the mode \"opportunistic\"";
    let cases = [
        (
            Setup {
                global_server: Some(0),
                ..Setup::default()
            },
            GLOBAL,
        ),
        // With a link-local address, a global server has the index of a link.
        (
            Setup {
                global_server: Some(IFINDEX),
                ..Setup::default()
            },
            GLOBAL,
        ),
        (
            Setup {
                delegates: Some(1),
                ..Setup::default()
            },
            "lookups can use delegated DNS servers, with the mode \"opportunistic\"",
        ),
        (
            Setup {
                other_link: Some("no"),
                global_mode: "yes",
                ..Setup::default()
            },
            "lookups can use the DNS servers of wlan4, with the mode \"no\"",
        ),
        (
            Setup {
                resolv_conf: "uplink",
                ..Setup::default()
            },
            "programs may bypass systemd-resolved, because /etc/resolv.conf is not its own",
        ),
        (
            Setup {
                servers_after: None,
                ..Setup::default()
            },
            "wlan3 has no DNS servers yet",
        ),
        (
            Setup {
                default_route: false,
                ..Setup::default()
            },
            "ordinary lookups do not go to wlan3",
        ),
    ];

    for (setup, reason) in cases {
        // The same goes for a link that is set through resolved.
        let unmanaged = Setup {
            managed: false,
            ..setup.clone()
        };
        assert_unconfirmed(setup, reason).await;
        assert_unconfirmed(unmanaged, reason).await;
    }
}

#[tokio::test]
async fn strict_is_confirmed_if_every_other_server_is_strict_too() {
    let setups = [
        Setup {
            global_server: Some(0),
            delegates: Some(1),
            other_link: Some("yes"),
            global_mode: "yes",
            ..Setup::default()
        },
        // Before systemd 258.
        Setup {
            delegates: None,
            ..Setup::default()
        },
        // DHCP takes a moment after joining.
        Setup {
            servers_after: Some(Duration::from_millis(500)),
            ..Setup::default()
        },
    ];

    for setup in setups {
        let mut session = Session::with_strict_home(setup).await;
        session.connect("home").await;
        let applied = "Connected to home, DoT set to strict on wlan3";
        assert_eq!(session.status(), (applied, false));
    }
}

#[tokio::test]
async fn strict_is_not_confirmed_if_another_domain_takes_all_lookups() {
    let global = Setup {
        global_server: Some(0),
        every_name: &[0],
        ..Setup::default()
    };
    let cases = [
        (global.clone(), "global DNS servers"),
        // Encrypted as well, but not by what was set for the link.
        (
            Setup {
                global_mode: "yes",
                ..global
            },
            "global DNS servers",
        ),
        (
            Setup {
                other_link: Some("yes"),
                every_name: &[IFINDEX + 1],
                ..Setup::default()
            },
            "the DNS servers of wlan4",
        ),
        (
            Setup {
                delegates: Some(1),
                delegates_claim_every_name: true,
                global_mode: "yes",
                ..Setup::default()
            },
            "delegated DNS servers",
        ),
    ];

    for (setup, others) in cases {
        for managed in [true, false] {
            let setup = Setup {
                managed,
                ..setup.clone()
            };
            let mut session = Session::with_strict_home(setup).await;

            session.connect("home").await;

            let shown = format!(
                "DoT not confirmed: Domains=~. sends all lookups to {others}. Connected to home"
            );
            assert_eq!(session.status(), (shown.as_str(), true));
            for entry in session.app.logs() {
                assert!(!entry.contains("DoT set to"), "{entry}");
            }
            // The reason is given once.
            session.assert_no_more_events().await;
        }
    }
}

#[tokio::test]
async fn strict_is_confirmed_if_the_link_gets_lookups_despite_such_a_domain() {
    let setups = [
        // The link has the domain too, so it is asked as well.
        Setup {
            global_server: Some(0),
            every_name: &[0, IFINDEX],
            global_mode: "yes",
            ..Setup::default()
        },
        // Without a server, the domain in `resolved.conf` claims nothing.
        Setup {
            every_name: &[0],
            ..Setup::default()
        },
    ];

    for setup in setups {
        let mut session = Session::with_strict_home(setup).await;
        session.connect("home").await;
        let applied = "Connected to home, DoT set to strict on wlan3";
        assert_eq!(session.status(), (applied, false));
    }
}

/// `resolved.conf` sends every lookup to its own server.
fn everything_goes_to_global_servers() -> Setup {
    Setup {
        global_server: Some(0),
        every_name: &[0],
        ..Setup::default()
    }
}

/// Down to the DNS servers, one typed in.
fn enter_a_dns_server() -> Vec<KeyCode> {
    let mut keys = vec![KeyCode::Down];
    keys.extend("9.9.9.9".chars().map(KeyCode::Char));
    keys
}

#[tokio::test]
async fn a_profile_without_effect_is_warned_about() {
    const REASON: &str = "Domains=~. sends all lookups to global DNS servers";
    // Choose Off, then go back up to the DNS servers.
    let mut servers_and_off = vec![KeyCode::Down, KeyCode::Down, KeyCode::Right, KeyCode::Up];
    servers_and_off.extend("9.9.9.9".chars().map(KeyCode::Char));
    let cases = [
        (enter_a_dns_server(), "home", "DNS servers of wlan3"),
        (servers_and_off, "home", "DNS servers and DoT mode of wlan3"),
        // Off without a profile.
        (Vec::new(), "eduroam", "DoT mode of wlan3"),
    ];

    for (keys, ssid, what) in cases {
        let setup = everything_goes_to_global_servers();
        let mut session = Session::with_home(setup, &keys).await;

        session.connect(ssid).await;
        session.until_warned().await;

        let shown = format!("No effect: {what}. {REASON}. Connected to {ssid}");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.last_log(), format!("[DNS] Warning: {shown}"));
        let footer = session.footer(80);
        assert!(footer.contains("No effect: D"), "{footer}");
    }
}

#[tokio::test]
async fn nothing_is_warned_about_while_the_profile_has_its_effect() {
    // Nothing is asked for, so nothing is without effect.
    let mut session = Session::start(everything_goes_to_global_servers()).await;
    session.connect("cafe").await;
    session.assert_no_more_events().await;
    assert_eq!(session.status(), ("Connected to cafe", false));

    // DNS servers that get their lookups.
    let mut session = Session::with_home(Setup::default(), &enter_a_dns_server()).await;
    session.connect("home").await;
    session.assert_no_more_events().await;
    assert_eq!(session.status(), ("Connected to home", false));
    // Looking changes nothing.
    assert!(session.dns.calls().is_empty());
}

#[tokio::test]
async fn a_reset_asks_for_tls_again_only_if_that_matters() {
    let cases = [
        // Off by default as well.
        (
            Setup {
                global_mode: "no",
                ..Setup::default()
            },
            false,
        ),
        // Nothing learned that resolved would have to forget.
        (
            Setup {
                servers_after: None,
                ..Setup::default()
            },
            false,
        ),
        (
            Setup {
                global_mode: "yes",
                ..Setup::default()
            },
            true,
        ),
    ];

    for (setup, matters) in cases {
        let mut session = Session::start(setup).await;
        session.connect("eduroam").await;
        session.connect("cafe").await;

        let reset = "Connected to cafe, DoT reset to default on wlan3";
        assert_eq!(session.status(), (reset, false));
        let calls = session.dns.calls();
        assert_eq!(calls.iter().any(|call| call == "resolved reset"), matters);
    }
}

#[tokio::test]
async fn a_reset_that_may_leave_dns_unencrypted_is_an_error() {
    let mut session = Session::start(Setup {
        global_mode: "yes",
        reset_polkit: Polkit::Denies,
        ..Setup::default()
    })
    .await;
    session.connect("eduroam").await;

    session.connect("cafe").await;

    assert!(session.dns.sends_plain_queries());
    let shown = "DoT not confirmed: queries may stay unencrypted, authorization denied or \
                 polkit not running. Connected to cafe";
    assert_eq!(session.status(), (shown, true));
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
            r#"networkd "yes""#,
            "resolved reset"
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
            // The default allows TLS, and resolved has learned to do without.
            "resolved reset",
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
