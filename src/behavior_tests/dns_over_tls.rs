//! DNS-over-TLS: which service is told, when netui believes that it is in use, and what the
//! footer and the log say. Everything runs on a private bus. `profiles.rs` is about the rest of
//! a profile.

use std::time::Duration;

use crossterm::event::KeyCode;

use super::{
    Harness,
    connected_profiles::Unclear,
    mock_bus::{
        PrivateBus,
        dns::{IFINDEX, Polkit, Setup},
        helper::Script,
        iwd::{Radio, network, network_path},
    },
    session::{DEFAULTS, STRICT, Session, Settings, soon},
    unkept::someone_sets,
};
use crate::{backend::DnsOverTlsMode, event::BackendEvent};

const OFF: Settings = Settings {
    dns_over_tls: DnsOverTlsMode::Off,
    ..DEFAULTS
};

const SERVERS: Settings = Settings {
    dns_servers: "9.9.9.9",
    ..DEFAULTS
};

const CONFIRMED: &str = "Connected to home, DoT strict kept on wlan3";
/// How a status ends if iwd says that the adapter has left the network.
const LOST: &str = "wlan3 is no longer connected to home. Wi-Fi home";
const MARKER: &str = "markers/unkept-dot-wlan3";

/// networkd does not manage the link, so only resolved can set the mode.
fn unmanaged() -> Setup {
    Setup {
        managed: false,
        ..Setup::default()
    }
}

/// What networkd is told over D-Bus outranks the profile until someone reverts it.
#[tokio::test]
async fn a_managed_link_is_set_through_its_profile_only() {
    let mut session = Session::with_home(Setup::default(), Script::default(), STRICT).await;

    session.connect_and_keep("home").await;

    assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
    assert!(session.dns.calls().is_empty());
    assert_eq!(session.dns.mode_in_use(), "yes");
    assert_eq!(session.status(), (CONFIRMED, false));
    assert_eq!(session.last_log(), CONFIRMED);
}

/// Without the helper, as in step 10.
#[tokio::test]
async fn an_unmanaged_link_is_set_through_resolved() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;

    session.connect_and_keep("home").await;

    assert_eq!(session.dns.calls(), [r#"resolved "yes""#]);
    assert_eq!(session.dns.mode_in_use(), "yes");
    assert_eq!(session.status(), (CONFIRMED, false));

    // The mode belongs to the link, so it is set each time, but it is not asked about again.
    session.connect("cafe").await;
    let reset = "Connected to cafe, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    session.connect("home").await;
    let in_use = "Connected to home, DoT strict in use on wlan3";
    assert_eq!(session.status(), (in_use, false));
    assert_eq!(session.dns.mode_in_use(), "yes");
}

#[tokio::test]
async fn an_unmanaged_link_gets_its_mode_back_without_a_y() {
    for (key, status) in [
        (
            Some(KeyCode::Char('n')),
            ("Profile undone. Connected to home", false),
        ),
        (
            None,
            (
                "Error: Profile undone, nobody kept it within 1 s. Connected to home",
                true,
            ),
        ),
    ] {
        let mut session = Session::with_home(unmanaged(), None, STRICT).await;
        session.connect_until_asked("home").await;
        assert_eq!(session.dns.mode_in_use(), "yes");
        if let Some(key) = key {
            session.press(key);
        }
        session.until_action_ends().await;

        assert_eq!(session.status(), status);
        assert_eq!(session.dns.calls(), [r#"resolved "yes""#, r#"resolved """#]);
        assert_eq!(session.dns.mode_in_use(), "opportunistic");
    }

    // Back to the mode that was kept, not to the default.
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.save("home", OFF);
    session.connect_until_asked("home").await;
    assert_eq!(session.dns.mode_in_use(), "no");
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    assert_eq!(session.dns.mode_in_use(), "yes");
}

/// resolved does not undo anything by itself.
#[tokio::test]
async fn netui_says_so_if_it_cannot_take_the_mode_back() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    session.connect_until_asked("home").await;
    session.dns.set_polkit(Polkit::Denies);

    session.press(KeyCode::Char('n'));
    session.until_action_ends().await;

    let shown = "Error: Not confirmed that the profile was undone: authorization denied or \
                 polkit not running. Connected to home";
    assert_eq!(session.status(), (shown, true));
    assert_eq!(session.dns.mode_in_use(), "yes");
}

/// resolved has taken the mode, but netui does not know.
#[tokio::test]
async fn a_mode_that_may_have_been_set_does_not_stay_for_the_next_network() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    session.connect_and_keep("home").await;
    session.connect("cafe").await;
    session.dns.change(|setup| setup.crashes = Some(true));
    session.connect("home").await;
    let unknown = "Error: DoT not confirmed: systemd-resolved ended without an answer. \
                   Connected to home";
    assert_eq!(session.status(), (unknown, true));
    assert_eq!(session.dns.mode_in_use(), "yes");

    session.connect("cafe").await;

    let reset = "Connected to cafe, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
}

/// resolved is still running then, so netui must not say that it has ended.
#[tokio::test]
async fn a_password_that_nobody_types_in_time_is_not_taken_for_a_crash() {
    const NO_ANSWER: &str = "no answer from polkit, maybe nobody typed the password in time";
    let limit = Duration::from_millis(100);
    let setup = Setup {
        polkit: Polkit::Waits,
        polkit_limit: limit,
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, STRICT).await;

    session.connect("home").await;

    let shown = format!("Error: DoT not confirmed: {NO_ANSWER}. Connected to home");
    assert_eq!(session.status(), (shown.as_str(), true));
    assert_eq!(session.dns.type_password().await, 0);
    assert_eq!(session.dns.mode_in_use(), "opportunistic");
    // The next start makes sure.
    assert_ne!(session.private.read(MARKER), "");
    session.restart();
    session.clean_up().await;
    assert_eq!(session.private.read(MARKER), "");
    assert_eq!(session.dns.calls().len(), 1);

    let setup = Setup {
        static_server: true,
        reset_polkit: Polkit::Waits,
        polkit_limit: limit,
        ..Setup::default()
    };
    let mut session = Session::with_home(setup, Script::default(), STRICT).await;
    session.connect("cafe").await;
    let question = session.connect_and_keep("home").await;
    let doubt = format!("DoT not confirmed: queries may stay unencrypted, {NO_ANSWER}");
    assert_eq!(question.doubts, [doubt]);
}

/// On both kinds of bus, because netui relies on what they do when resolved ends.
#[tokio::test]
async fn a_crash_is_not_taken_for_a_password_that_nobody_types() {
    for private in [PrivateBus::start(), PrivateBus::start_broker().await] {
        let setup = Setup {
            crashes: Some(false),
            ..unmanaged()
        };
        let home = network("home", "psk", -4000).known();
        let mut session = Session::with_bus(private, setup, None, vec![home]).await;
        session.save("home", STRICT);

        session.connect("home").await;

        let shown = "Error: DoT not confirmed: systemd-resolved ended without an answer. \
                     Connected to home";
        assert_eq!(session.status(), (shown, true));
    }
}

/// Then the kept mode is on trial again, as for every profile. resolved can fail to undo it after
/// it has taken the mode or while it goes on with another one.
#[tokio::test]
async fn a_kept_mode_is_asked_about_again_if_another_one_could_not_be_undone() {
    for ignores_modes in [false, true] {
        let mut session = Session::with_home(unmanaged(), None, STRICT).await;
        session.connect_and_keep("home").await;
        session.disconnect("home").await;
        session.save("home", OFF);
        if ignores_modes {
            // It drops the kept one, and does not take a new one.
            someone_sets(&session.private, "opportunistic").await;
            session.dns.change(|setup| setup.ignores_modes = true);
            session.connect("home").await;
            session.dns.change(|setup| setup.ignores_modes = false);
        } else {
            session.connect_until_asked("home").await;
            session.dns.set_polkit(Polkit::Denies);
            session.press(KeyCode::Char('n'));
            session.until_action_ends().await;
            session.dns.set_polkit(Polkit::Allows);
        }
        let (status, _) = session.status();
        assert!(
            status.contains("Not confirmed that the profile was undone"),
            "{status}"
        );

        session.save("home", STRICT);
        session.connect_and_keep("home").await;

        assert_eq!(session.status(), (CONFIRMED, false));
        assert_eq!(session.dns.mode_in_use(), "yes");
    }
}

#[tokio::test]
async fn nothing_is_sent_without_a_chosen_mode() {
    for setup in [Setup::default(), unmanaged()] {
        let mut session = Session::start(setup, Script::default()).await;

        session.connect("home").await;
        assert_eq!(session.status(), ("Connected to home", false));
        session.disconnect("home").await;
        assert_eq!(session.status(), ("Disconnected from home", false));
        // eduroam as well: netui has set nothing that has to be undone.
        session.connect("home").await;
        session.disconnect("eduroam").await;

        assert!(session.dns.calls().is_empty());
        assert!(session.helper().calls().is_empty());
    }
}

#[tokio::test]
async fn a_failure_is_shown_and_never_looks_like_success() {
    let failures = [
        (
            Setup {
                polkit: Polkit::Denies,
                ..unmanaged()
            },
            "DoT not set to strict: authorization denied or polkit not running",
        ),
        (
            Setup {
                polkit: Polkit::HasNoAgent,
                ..unmanaged()
            },
            "DoT not set to strict: authorization needed, but no polkit agent is running",
        ),
        (
            Setup {
                polkit: Polkit::Waits,
                ..unmanaged()
            },
            "DoT not confirmed: timed out: systemd-resolved did not answer",
        ),
        (
            Setup {
                resolved_runs: false,
                ..unmanaged()
            },
            "DoT not set to strict: systemd-resolved is unavailable",
        ),
        // Accepted, but networkd has taken over the link right after that.
        (
            Setup {
                takeover: Some(Duration::from_millis(100)),
                ..unmanaged()
            },
            "DoT not set to strict: systemd-resolved uses the mode \"opportunistic\" instead",
        ),
    ];

    for (setup, reason) in failures {
        let mut session = Session::with_home(setup, None, STRICT).await;
        session.start_connection("home");

        session
            .apply_until(|event| {
                matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("DoT"))
            })
            .await;
        assert_eq!(session.status(), ("DoT pending. Connected to home", false));
        session.until_action_ends().await;

        let shown = format!("Error: {reason}. Connected to home");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.last_log(), shown);
        for entry in session.netui.app.logs() {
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
    let session = assert_doubted(setup, reason).await;
    assert!(session.dns.sends_plain_queries(), "{reason}");
}

async fn assert_doubted(setup: Setup, reason: &str) -> Session {
    let mut session = Session::with_home(setup, Script::default(), STRICT).await;

    let question = session.connect_and_keep("home").await;

    assert_eq!(session.dns.mode_in_use(), "yes");
    // The user decides with that in mind, and is told again.
    let doubt = format!("DoT not confirmed: {reason}");
    assert_eq!(question.doubts, std::slice::from_ref(&doubt));
    let shown = format!("Error: {doubt}. Connected to home, profile kept");
    assert_eq!(session.status(), (shown.as_str(), true));
    let footer = session.footer(80);
    assert!(footer.contains("DoT not confirmed: "), "{footer}");
    session
}

/// resolved has used the server without TLS for the network before, and goes on with that.
#[tokio::test]
async fn strict_is_not_confirmed_if_resolved_may_go_on_with_plain_dns() {
    let refusals = [
        (
            Polkit::Denies,
            "queries may stay unencrypted, authorization denied or polkit not running",
        ),
        (
            Polkit::HasNoAgent,
            "queries may stay unencrypted, authorization needed, but no polkit agent is running",
        ),
        (Polkit::Waits, "timed out: systemd-resolved did not answer"),
    ];

    for (reset_polkit, reason) in refusals {
        let setup = Setup {
            static_server: true,
            reset_polkit,
            ..Setup::default()
        };
        let mut session = Session::with_home(setup, Script::default(), STRICT).await;
        session.connect("cafe").await;

        let question = session.connect_and_keep("home").await;

        assert_eq!(session.dns.calls(), ["resolved reset"]);
        assert!(session.dns.sends_plain_queries(), "{reason}");
        assert_eq!(question.doubts, [format!("DoT not confirmed: {reason}")]);
        assert!(session.netui.app.status_is_error());
    }
}

#[tokio::test]
async fn resolved_starts_over_with_a_server_that_the_network_before_had_too() {
    let setup = Setup {
        static_server: true,
        ..Setup::default()
    };
    let mut session = Session::with_home(setup, Script::default(), STRICT).await;
    session.connect("cafe").await;

    session.connect_and_keep("home").await;

    assert_eq!(session.dns.calls(), ["resolved reset"]);
    assert_eq!(session.status(), (CONFIRMED, false));

    // Again for a profile that was kept.
    session.connect("cafe").await;
    session.connect("home").await;
    assert_eq!(session.dns.calls().len(), 2);
    let in_use = "Connected to home, DoT strict in use on wlan3";
    assert_eq!(session.status(), (in_use, false));
}

/// The mode is strict on both networks, but resolved goes on with what it learned before.
#[tokio::test]
async fn a_strict_network_before_is_no_proof_that_resolved_uses_tls() {
    let setup = Setup {
        static_server: true,
        reset_polkit: Polkit::Denies,
        ..Setup::default()
    };
    let mut session = Session::with_home(setup, Script::default(), STRICT).await;
    session.connect("cafe").await;
    session.connect_and_keep("home").await;
    assert!(session.netui.app.status_is_error());
    session.save("cafe", STRICT);

    let question = session.connect_and_keep("cafe").await;

    assert!(session.dns.sends_plain_queries());
    assert_eq!(question.doubts.len(), 1, "{:?}", session.status());
    assert!(session.netui.app.status_is_error());
}

#[zbus::proxy(
    interface = "net.connman.iwd.Network",
    default_service = "net.connman.iwd"
)]
trait Network {
    fn connect(&self) -> zbus::Result<()>;
}

/// iwd joins a saved network without netui.
pub async fn iwd_joins(session: &Session, ssid: &str) {
    let connection = session.private.connect().await;
    let network = NetworkProxy::builder(&connection)
        .path(network_path(3, ssid, "psk"))
        .build()
        .await
        .expect("iwd");
    network.connect().await.expect("joined");
}

/// iwd can have been somewhere else since, so that resolved uses plain DNS again. The mode
/// does not show that, because it is strict again.
#[tokio::test]
async fn strict_is_not_confirmed_because_it_was_before() {
    for reset_polkit in [Polkit::Allows, Polkit::Denies] {
        for is_kept in [false, true] {
            let setup = Setup {
                static_server: true,
                ..Setup::default()
            };
            let mut session = Session::with_home(setup, Script::default(), STRICT).await;
            session.save("eduroam", STRICT);
            if is_kept {
                session.connect_and_keep("eduroam").await;
            }
            session.connect_and_keep("home").await;
            assert_eq!(session.status(), (CONFIRMED, false));

            iwd_joins(&session, "cafe").await;
            assert!(session.dns.sends_plain_queries());
            iwd_joins(&session, "home").await;
            assert_eq!(session.dns.mode_in_use(), "yes");
            assert!(session.dns.sends_plain_queries());

            session
                .dns
                .change(|setup| setup.reset_polkit = reset_polkit);
            if is_kept {
                session.connect("eduroam").await;
            } else {
                session.connect_and_keep("eduroam").await;
            }

            // Either resolved has started over, or netui says that it is not confirmed.
            let is_encrypted = reset_polkit == Polkit::Allows;
            assert_eq!(session.dns.sends_plain_queries(), !is_encrypted);
            assert_eq!(session.netui.app.status_is_error(), !is_encrypted);
            let doubt = "Error: DoT not confirmed: queries may stay unencrypted";
            let is_doubted = session.netui.app.status_message().starts_with(doubt);
            assert_eq!(is_doubted, !is_encrypted, "{:?}", session.status());
        }
    }
}

/// Nothing has happened between these networks, but netui cannot tell. So this can ask for a
/// password each time.
#[tokio::test]
async fn resolved_starts_over_between_strict_networks_with_the_same_server() {
    let setup = Setup {
        static_server: true,
        ..Setup::default()
    };
    let mut session = Session::with_home(setup, Script::default(), STRICT).await;
    session.save("cafe", STRICT);
    session.connect_and_keep("home").await;
    let calls = session.dns.calls().len();

    session.connect_and_keep("cafe").await;
    session.connect("home").await;

    assert_eq!(session.dns.calls().len(), calls + 2);
    assert!(!session.netui.app.status_is_error());
}

/// Or netui would ask for a password at nearly every connection.
#[tokio::test]
async fn resolved_need_not_start_over_if_the_link_was_without_the_server() {
    let mut session = Session::with_home(Setup::default(), Script::default(), STRICT).await;
    session.connect("cafe").await;
    session.iwd.set_radio(Radio {
        leaving: Duration::from_millis(300),
        ..Radio::default()
    });

    session.connect_and_keep("home").await;

    assert!(session.dns.calls().is_empty());
    assert_eq!(session.status(), (CONFIRMED, false));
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
        let mut session = Session::with_home(setup, Script::default(), STRICT).await;
        let question = session.connect_and_keep("home").await;
        assert!(question.doubts.is_empty());
        assert_eq!(session.status(), (CONFIRMED, false));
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
            let reason = format!("Domains=~. sends all lookups to {others}");
            assert_doubted(setup, &reason).await;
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
        let mut session = Session::with_home(setup, Script::default(), STRICT).await;
        session.connect_and_keep("home").await;
        assert_eq!(session.status(), (CONFIRMED, false));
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

#[tokio::test]
async fn a_profile_without_effect_is_warned_about() {
    const REASON: &str = "Domains=~. sends all lookups to global DNS servers";
    let servers_and_off = Settings {
        dns_over_tls: DnsOverTlsMode::Off,
        ..SERVERS
    };
    let cases = [
        (Some(SERVERS), "home", "DNS servers of wlan3"),
        (
            Some(servers_and_off),
            "home",
            "DNS servers and DoT mode of wlan3",
        ),
        // Off without a profile.
        (None, "eduroam", "DoT mode of wlan3"),
    ];

    for (settings, ssid, what) in cases {
        let setup = everything_goes_to_global_servers();
        let mut session = Session::start(setup, Script::default()).await;
        if let Some(settings) = settings {
            session.save(ssid, settings);
        }

        let question = session.connect_and_keep(ssid).await;

        let doubt = format!("No effect: {what}. {REASON}");
        assert_eq!(question.doubts, std::slice::from_ref(&doubt));
        let shown = format!("Error: {doubt}. Connected to {ssid}, profile kept");
        assert_eq!(session.status(), (shown.as_str(), true));
        let footer = session.footer(80);
        assert!(footer.contains("No effect: "), "{footer}");
    }
}

/// Neither the servers of the link nor its mode are used for ordinary lookups then.
#[tokio::test]
async fn a_link_without_ordinary_lookups_is_warned_about() {
    const NO_ROUTE: &str =
        "wlan3 is not a default route for DNS, so ordinary lookups do not use it";
    let no_route = Setup {
        default_route: false,
        ..Setup::default()
    };
    let with_global_server = Setup {
        global_server: Some(0),
        ..no_route.clone()
    };
    let without_servers = Setup {
        servers_after: None,
        ..Setup::default()
    };
    for (setup, reason) in [
        (no_route, NO_ROUTE),
        (with_global_server, NO_ROUTE),
        (without_servers, "wlan3 has no DNS servers yet"),
    ] {
        let unmanaged = Setup {
            managed: false,
            ..setup.clone()
        };
        let mut cases = vec![
            (setup.clone(), OFF, "DoT mode of wlan3"),
            (unmanaged, OFF, "DoT mode of wlan3"),
        ];
        if reason == NO_ROUTE {
            cases.push((setup, SERVERS, "DNS servers of wlan3"));
        }
        for (setup, settings, what) in cases {
            let mut session = Session::with_home(setup, Script::default(), settings).await;

            let question = session.connect_and_keep("home").await;

            let doubt = format!("No effect: {what}. {reason}");
            assert_eq!(question.doubts, std::slice::from_ref(&doubt));
            let shown = format!("Error: {doubt}. Connected to home, profile kept");
            assert_eq!(session.status(), (shown.as_str(), true));
        }
    }

    // The link claims every name, so it gets the lookups nevertheless.
    let setup = Setup {
        default_route: false,
        every_name: &[IFINDEX],
        global_server: Some(0),
        ..Setup::default()
    };
    let mut session = Session::with_home(setup, Script::default(), SERVERS).await;
    let question = session.connect_and_keep("home").await;
    assert!(question.doubts.is_empty(), "{:?}", question.doubts);
    assert!(!session.netui.app.status_is_error());
}

#[tokio::test]
async fn nothing_is_warned_about_while_the_profile_has_its_effect() {
    // Nothing is asked for, so nothing is without effect.
    let setup = everything_goes_to_global_servers();
    let mut session = Session::start(setup, Script::default()).await;
    session.connect("cafe").await;
    session.assert_no_more_events().await;
    assert_eq!(session.status(), ("Connected to cafe", false));

    // DNS servers that get their lookups.
    let mut session = Session::with_home(Setup::default(), Script::default(), SERVERS).await;
    let question = session.connect_and_keep("home").await;
    assert!(question.doubts.is_empty());
    let kept = "Connected to home, DNS 9.9.9.9 kept on wlan3";
    assert_eq!(session.status(), (kept, false));
    // Looking changes nothing.
    assert!(session.dns.calls().is_empty());
}

#[tokio::test]
async fn the_mode_of_one_network_does_not_stay_for_the_next() {
    let mut session = Session::start(unmanaged(), None).await;

    session.connect_and_keep("eduroam").await;
    let off = "Connected to eduroam, DoT off kept on wlan3";
    assert_eq!(session.status(), (off, false));
    session.connect("cafe").await;
    let reset = "Connected to cafe, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    session.connect("home").await;
    assert_eq!(session.status(), ("Connected to home", false));

    assert_eq!(session.dns.calls(), [r#"resolved "no""#, r#"resolved """#]);
}

#[tokio::test]
async fn leaving_eduroam_resets_the_mode() {
    let mut session = Session::start(unmanaged(), None).await;
    session.connect_and_keep("eduroam").await;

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

/// resolved has dropped the mode by itself then, and refuses the call.
#[tokio::test]
async fn nothing_is_left_to_reset_once_networkd_manages_the_link() {
    let mut session = Session::start(unmanaged(), None).await;
    session.connect_and_keep("eduroam").await;
    session.dns.change(|setup| setup.managed = true);

    session.connect("cafe").await;

    assert!(!session.netui.app.status_is_error());
    assert_eq!(session.dns.mode_in_use(), "opportunistic");
}

#[tokio::test]
async fn a_refused_mode_is_not_reset_but_an_unanswered_one_is() {
    for (polkit, is_reset) in [(Polkit::Denies, false), (Polkit::Waits, true)] {
        let setup = Setup {
            polkit,
            ..unmanaged()
        };
        let mut session = Session::with_home(setup, None, STRICT).await;
        session.connect("home").await;
        assert!(session.netui.app.status_is_error());
        let before = session.dns.calls().len();

        session.dns.set_polkit(Polkit::Allows);
        session.connect("cafe").await;

        // netui cannot see that nobody can allow what it has stopped waiting for.
        assert_eq!(session.dns.calls().len() > before, is_reset);
        assert!(!session.netui.app.status_is_error());
    }
}

#[tokio::test]
async fn a_new_connection_does_not_wait_for_the_reset_after_the_last_one() {
    let mut session = Session::start(unmanaged(), None).await;
    session.connect_and_keep("eduroam").await;
    session.dns.set_polkit(Polkit::Waits);
    session.start_connection("cafe");
    session.until_action_ends().await;
    assert_eq!(session.status(), ("DoT pending. Connected to cafe", false));
    let is_asked = || session.dns.calls().len() == 2;
    soon("netui resets the mode", is_asked).await;

    session.dns.set_polkit(Polkit::Allows);
    session.connect("home").await;

    let reset = "Connected to home, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    let stopped = "[DNS] Stopped waiting for DoT because of a new action";
    assert!(session.netui.app.logs().any(|entry| entry == stopped));
}

/// A mode that nobody has kept is taken back, also if the call for it cannot be.
#[tokio::test]
async fn canceling_while_the_mode_is_set_takes_it_back() {
    let pending = |event: &BackendEvent| matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("DoT pending"));

    // resolved has it already, and netui is still checking.
    let setup = Setup {
        servers_after: None,
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, STRICT).await;
    session.start_connection("home");
    session.apply_until(pending).await;
    soon("the mode is set", || session.dns.mode_in_use() == "yes").await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;
    let undone = ("Profile undone. Connected to home", false);
    assert_eq!(session.status(), undone);
    assert_eq!(session.dns.calls(), [r#"resolved "yes""#, r#"resolved """#]);
    assert_eq!(session.dns.mode_in_use(), "opportunistic");

    // polkit is still asking.
    let setup = Setup {
        polkit: Polkit::Waits,
        ..unmanaged()
    };
    let mut session = Session::with_home(setup, None, STRICT).await;
    session.start_connection("home");
    session.apply_until(pending).await;
    soon("polkit asks", || session.dns.calls().len() == 1).await;
    session.dns.set_polkit(Polkit::Allows);
    session.press(KeyCode::Esc);
    let canceling = "Canceling. Close any question for a password. Connected to home";
    session
        .apply_until(
            |event| matches!(event, BackendEvent::ActionProgress(text) if text == canceling),
        )
        .await;
    session.until_action_ends().await;
    // The mode was never set, so nobody is asked for another password to undo it.
    assert_eq!(session.dns.calls(), [r#"resolved "yes""#]);
    assert_eq!(session.dns.mode_in_use(), "opportunistic");
    let shown = "Error: DoT not confirmed: timed out: systemd-resolved did not answer. \
                 Connected to home";
    assert_eq!(session.status(), (shown, true));
    // netui cannot see that polkit has dropped the question, so the next network does not rely
    // on it.
    session.connect("cafe").await;
    assert_eq!(session.dns.calls().len(), 2);
}

/// Then there is nothing to take back.
#[tokio::test]
async fn canceling_while_a_kept_mode_is_set_again_is_not_a_success() {
    for (has_left, outcome) in [(false, "Connected to home"), (true, "Wi-Fi home")] {
        let mut session = Session::with_home(unmanaged(), None, STRICT).await;
        session.connect_and_keep("home").await;
        session.disconnect("home").await;
        session.dns.set_polkit(Polkit::Waits);
        let calls = session.dns.calls().len();

        session.start_connection("home");
        soon("polkit asks", || session.dns.calls().len() > calls).await;
        if has_left {
            iwd_joins(&session, "cafe").await;
        }
        session.press(KeyCode::Esc);
        session.until_action_ends().await;

        let shown = format!("Error: DoT not confirmed: canceled while it was being set. {outcome}");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.dns.calls().len(), calls + 1);
    }
}

/// The mode belongs to the link, whatever it is connected to.
#[tokio::test]
async fn an_answer_after_a_move_does_not_keep_the_mode_for_the_network_before() {
    let left = format!("Error: Profile undone: {LOST}");
    let nobody = "Error: Profile undone, nobody kept it within 1 s. Wi-Fi home";
    for (key, status) in [
        (Some('y'), (left.as_str(), true)),
        (Some('n'), ("Profile undone. Wi-Fi home", false)),
        (None, (nobody, true)),
    ] {
        let mut session = Session::with_home(unmanaged(), None, STRICT).await;
        session.connect_until_asked("home").await;
        iwd_joins(&session, "cafe").await;
        if let Some(key) = key {
            session.press(KeyCode::Char(key));
        }
        session.until_action_ends().await;

        assert_eq!(session.status(), status);
        assert_eq!(session.dns.calls(), [r#"resolved "yes""#, r#"resolved """#]);
        assert_eq!(session.dns.mode_in_use(), "opportunistic");
        for marker in [MARKER, "markers/kept-dot-wlan3"] {
            assert_eq!(session.private.read(marker), "", "{marker}");
        }
        // It was not kept, so netui asks again.
        session.connect_and_keep("home").await;
        assert_eq!(session.status(), (CONFIRMED, false));
    }

    // networkd uses the profile for its own network only, so it is kept.
    let mut session = Session::with_home(Setup::default(), Script::default(), STRICT).await;
    session.connect_until_asked("home").await;
    iwd_joins(&session, "cafe").await;
    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;
    let kept = "Error: Profile kept, but not in use: systemd-networkd uses \
                /etc/systemd/network/20-wifi.network instead. Connected to home";
    assert_eq!(session.status(), (kept, true));
    assert_eq!(session.profile_of("home"), Some(STRICT.profile()));
}

#[tokio::test]
async fn a_mode_is_not_in_use_for_a_network_that_was_left_while_polkit_asked() {
    for is_kept in [false, true] {
        let mut session = Session::with_home(unmanaged(), None, STRICT).await;
        if is_kept {
            session.connect_and_keep("home").await;
            session.disconnect("home").await;
        }
        session.dns.set_polkit(Polkit::Waits);
        let calls = session.dns.calls().len();
        session.start_connection("home");
        soon("polkit asks", || session.dns.calls().len() > calls).await;

        iwd_joins(&session, "cafe").await;
        session.dns.set_polkit(Polkit::Allows);
        assert_eq!(session.dns.type_password().await, 1);
        session.until_action_ends().await;

        // Only what is on trial is undone.
        let (state, mode) = if is_kept {
            ("not in use", "yes")
        } else {
            ("undone", "opportunistic")
        };
        let shown = format!("Error: Profile {state}: {LOST}");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.dns.mode_in_use(), mode);
    }
}

#[tokio::test]
async fn no_mode_is_sent_if_the_adapter_moves_right_after_joining() {
    for is_kept in [false, true] {
        let mut session = Session::with_home(unmanaged(), None, STRICT).await;
        if is_kept {
            session.connect_and_keep("home").await;
            session.disconnect("home").await;
        }
        let calls = session.dns.calls().len();
        let joined = session.iwd.joined(3);
        // iwd has joined it, but has not told netui yet.
        session.iwd.delay("Connect", Duration::from_millis(300));
        session.start_connection("home");
        soon("iwd joins", || joined() == Some("home")).await;
        iwd_joins(&session, "cafe").await;
        session.until_action_ends().await;

        let shown = format!("Error: DoT not set to strict: {LOST}");
        assert_eq!(session.status(), (shown.as_str(), true));
        assert_eq!(session.dns.calls().len(), calls);
        assert_eq!(session.private.read(MARKER), "");
    }
}

/// When iwd stops saying that the adapter is connected to `home`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Since {
    Joining,
    Sending,
    Asking,
}

/// iwd most likely joins `home` again by itself, and that must not be without the mode.
async fn assert_strict_in_spite_of(unclear: Unclear, since: Since, is_kept: bool) {
    let case = format!("{unclear:?}, {since:?}, {is_kept}");
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    if is_kept {
        session.connect_and_keep("home").await;
        session.disconnect("home").await;
    }
    let calls = session.dns.calls().len();
    match since {
        Since::Joining => {
            let joined = session.iwd.joined(3);
            // iwd has joined it, but has not told netui yet.
            session.iwd.delay("Connect", Duration::from_millis(300));
            session.start_connection("home");
            soon("iwd joins", || joined() == Some("home")).await;
            unclear.begin(&session).await;
        }
        Since::Sending => {
            session.dns.set_polkit(Polkit::Waits);
            session.start_connection("home");
            soon("polkit asks", || session.dns.calls().len() > calls).await;
            unclear.begin(&session).await;
            session.dns.set_polkit(Polkit::Allows);
            assert_eq!(session.dns.type_password().await, 1);
        }
        Since::Asking => session.start_connection("home"),
    }
    if !is_kept {
        session.until_asked().await;
        if since == Since::Asking {
            unclear.begin(&session).await;
        }
        session.press(KeyCode::Char('y'));
    }
    session.until_action_ends().await;
    unclear.end(&session).await;

    let status = session.status().0;
    assert!(status.contains("Connected to home, "), "{case}: {status}");
    let state = if is_kept { "in use" } else { "kept" };
    assert!(status.contains(state), "{case}: {status}");
    assert_eq!(
        session.dns.calls()[calls..],
        [r#"resolved "yes""#],
        "{case}"
    );
    assert_eq!(session.dns.mode_in_use(), "yes", "{case}");
    assert_eq!(session.private.read(MARKER), "", "{case}");
    let kept = session.private.read("markers/kept-dot-wlan3");
    assert!(kept.contains(r#""yes""#), "{case}: {kept}");
}

#[tokio::test]
async fn a_mode_is_sent_if_iwd_does_not_name_another_network() {
    for unclear in Unclear::ALL.into_iter().chain([Unclear::Silent]) {
        for is_kept in [false, true] {
            assert_strict_in_spite_of(unclear, Since::Joining, is_kept).await;
        }
    }
}

#[tokio::test]
async fn a_mode_that_was_sent_stays_if_iwd_does_not_name_another_network() {
    for unclear in Unclear::ALL.into_iter().chain([Unclear::Silent]) {
        for is_kept in [false, true] {
            assert_strict_in_spite_of(unclear, Since::Sending, is_kept).await;
        }
    }
}

#[tokio::test]
async fn a_y_counts_if_iwd_does_not_name_another_network() {
    for unclear in Unclear::ALL.into_iter().chain([Unclear::Silent]) {
        assert_strict_in_spite_of(unclear, Since::Asking, false).await;
    }
}

/// Then there is nothing to disconnect from.
#[tokio::test]
async fn canceling_after_a_move_does_not_claim_the_connection() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    // netui is still asking iwd when the user cancels.
    session
        .iwd
        .delay("ConnectedNetwork", Duration::from_millis(300));
    session.start_connection("home");
    let pending = |event: &BackendEvent| matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("DoT pending"));
    session.apply_until(pending).await;
    iwd_joins(&session, "cafe").await;
    session.press(KeyCode::Esc);
    session.until_action_ends().await;

    assert_eq!(session.status(), ("Connection to home canceled", false));
    assert!(session.dns.calls().is_empty());
    assert!(session.is_connected());
}

#[test]
fn only_a_failure_replaces_a_newer_status() {
    let mut harness = Harness::new();
    assert!(harness.app.begin_action());
    let action = harness.app.action_number();
    let pending = "DoT pending. Connected to home";
    harness.apply(BackendEvent::ActionCompleted(Ok(pending.into())));
    let ended = |result| BackendEvent::DnsOverTlsSet { action, result };

    harness.app.toggle_show_ipv6();
    harness.apply(ended(Ok("Connected to home, DoT set to strict".into())));
    assert_eq!(harness.app.status_message(), "IPv6 display: enabled");
    harness.apply(ended(Err("DoT not set to strict".into())));

    assert_eq!(harness.app.status_message(), "DoT not set to strict");
    assert!(harness.app.status_is_error());
    assert_eq!(
        harness.app.logs().collect::<Vec<_>>(),
        [
            pending,
            "[DNS] Connected to home, DoT set to strict",
            "[DNS] Error: DoT not set to strict",
        ]
    );
}

/// Both say the same while their reset is pending. See `DESIGN.md`, F11.
#[test]
fn a_reset_replaces_only_the_status_of_its_own_adapter() {
    let mut harness = Harness::new();
    let pending = "DoT pending. Connected to home";
    assert!(harness.app.begin_action());
    let on_wlan3_action = harness.app.action_number();
    harness.apply(BackendEvent::ActionCompleted(Ok(pending.into())));
    assert!(harness.app.begin_action());
    let on_wlan4_action = harness.app.action_number();
    harness.apply(BackendEvent::ActionCompleted(Ok(pending.into())));

    let on_wlan3 = "Connected to home, DoT reset to default on wlan3";
    harness.apply(BackendEvent::DnsOverTlsSet {
        action: on_wlan3_action,
        result: Ok(on_wlan3.into()),
    });
    assert_eq!(harness.app.status_message(), pending);
    assert_eq!(
        harness.app.logs().last(),
        Some(format!("[DNS] {on_wlan3}").as_str())
    );

    let on_wlan4 = "Connected to home, DoT reset to default on wlan4";
    harness.apply(BackendEvent::DnsOverTlsSet {
        action: on_wlan4_action,
        result: Ok(on_wlan4.into()),
    });
    assert_eq!(harness.app.status_message(), on_wlan4);
    assert!(!harness.app.status_is_error());
}
