//! Profiles of Ethernet links, which are applied as soon as they are saved. `profiles.rs` is
//! about what they have in common with those of Wi-Fi networks.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use netui_helper::Profile;

use super::{
    mock_bus::{
        dns::{Polkit, Setup},
        helper::{Reply, Script},
    },
    session::{DEFAULTS, EVERYTHING, STRICT, Session, Settings, soon},
};
use crate::{
    app::{App, BackendEvent, KeepQuestion},
    backend::{DnsOverTlsMode, Ipv4Method},
    handle_terminal_event,
};

const APPLY: &str = "Apply eth0";
const KEPT: &str =
    "Ethernet eth0, 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict kept on eth0";

const SERVERS: Settings = Settings {
    dns_servers: "9.9.9.9",
    ..DEFAULTS
};

const OFF: Settings = Settings {
    dns_over_tls: DnsOverTlsMode::Off,
    ..DEFAULTS
};

async fn managed(script: Script) -> Session {
    Session::with_ethernet(Setup::default(), script).await
}

fn profile(session: &Session) -> Option<Profile> {
    session.profile_of("")
}

/// Fails if netui does not ask about the profile.
async fn save_until_asked(session: &mut Session, settings: Settings) -> KeepQuestion {
    session.save("eth0", settings);
    session.until_asked().await
}

async fn answer(session: &mut Session, key: KeyCode) {
    session.press(key);
    until_action_ends(session).await;
}

async fn save_and_keep(session: &mut Session, settings: Settings) {
    save_until_asked(session, settings).await;
    answer(session, KeyCode::Char('y')).await;
}

/// Fails if netui asks about the profile.
async fn save(session: &mut Session, settings: Settings) {
    session.save("eth0", settings);
    until_action_ends(session).await;
}

/// No Wi-Fi network has anything to do with this.
async fn until_action_ends(session: &mut Session) {
    session.until_action_ends().await;
    for entry in session.app.logs() {
        let entry = entry.to_lowercase();
        assert!(!entry.contains("connect"), "{entry}");
    }
}

/// What the editor shows. Closes it again.
fn shown(session: &mut Session) -> Profile {
    session.app.begin_config_edit().expect("a row");
    let profile = session.app.edit_config().profile().expect("a profile");
    session.press(KeyCode::Esc);
    profile
}

#[tokio::test]
async fn a_saved_profile_is_in_use_at_once_and_stays_after_a_y() {
    let mut session = managed(Script::default()).await;

    let question = save_until_asked(&mut session, EVERYTHING).await;

    assert_eq!(session.helper().calls(), [APPLY]);
    assert_eq!(profile(&session), Some(EVERYTHING.profile()));
    assert!(question.doubts.is_empty());
    let screen = session.screen(100, 24);
    let asked = "Keep 192.0.2.10/24 via 192.0.2.1, DNS 9.9.9.9, DoT strict on eth0?";
    assert!(screen.contains(asked), "{screen}");
    assert!(!screen.contains("Network:"), "{screen}");

    answer(&mut session, KeyCode::Char('y')).await;

    assert_eq!(session.status(), (KEPT, false));
    assert_eq!(session.last_log(), KEPT);
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
    assert_eq!(profile(&session), Some(EVERYTHING.profile()));
    assert_eq!(shown(&mut session), EVERYTHING.profile());
}

/// iwd would refuse this for Wi-Fi, and only for its own adapters.
#[tokio::test]
async fn an_ethernet_profile_has_nothing_to_do_with_iwd() {
    let mut session = managed(Script::default()).await;
    session.iwd.set_configures_network(Some(true));

    save_and_keep(&mut session, EVERYTHING).await;

    assert_eq!(session.status(), (KEPT, false));
}

#[tokio::test]
async fn a_kept_profile_is_only_checked_when_it_is_saved_again() {
    let mut session = managed(Script::default()).await;
    save_and_keep(&mut session, EVERYTHING).await;

    save(&mut session, EVERYTHING).await;

    let in_use = KEPT.replace("kept", "in use");
    assert_eq!(session.status(), (in_use.as_str(), false));
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
    // resolved may have learned to use plain DNS meanwhile, and would not say so.
    assert_eq!(session.dns.calls(), ["resolved reset"]);

    session
        .dns
        .change(|setup| setup.earlier_file = Some("/etc/systemd/network/00-lan.network"));
    save(&mut session, EVERYTHING).await;
    let not_in_use = "Error: Profile not in use: systemd-networkd uses \
                      /etc/systemd/network/00-lan.network instead. Ethernet eth0";
    assert_eq!(session.status(), (not_in_use, true));

    // So it is applied the next time.
    session.dns.change(|setup| setup.earlier_file = None);
    save_and_keep(&mut session, EVERYTHING).await;
    assert_eq!(session.status(), (KEPT, false));
}

#[tokio::test]
async fn a_profile_that_is_undone_is_not_shown_as_the_one_in_use() {
    for before in [None, Some(SERVERS)] {
        for (key, status, is_error) in [
            (
                Some(KeyCode::Char('n')),
                "Profile undone. Ethernet eth0",
                false,
            ),
            (Some(KeyCode::Esc), "Profile undone. Ethernet eth0", false),
            (
                None,
                "Error: Profile undone, nobody kept it within 1 s. Ethernet eth0",
                true,
            ),
        ] {
            let mut session = managed(Script::default()).await;
            if let Some(before) = before {
                save_and_keep(&mut session, before).await;
            }

            save_until_asked(&mut session, EVERYTHING).await;
            match key {
                Some(key) => answer(&mut session, key).await,
                None => until_action_ends(&mut session).await,
            }

            assert_eq!(session.status(), (status, is_error));
            assert_eq!(profile(&session), before.map(Settings::profile));
            let expected = before.unwrap_or(DEFAULTS).profile();
            assert_eq!(shown(&mut session), expected);
        }
    }
}

#[tokio::test]
async fn a_profile_that_is_not_in_use_is_undone_without_asking() {
    let cases = [
        Setup {
            address_state: "configuring",
            ..Setup::default()
        },
        // networkd sets no address then.
        Setup {
            has_cable: false,
            ..Setup::default()
        },
    ];
    for setup in cases {
        let mut session = Session::with_ethernet(setup, Script::default()).await;

        save(&mut session, EVERYTHING).await;

        let undone = "Error: Profile undone: systemd-networkd has not set 192.0.2.10/24. \
                      Ethernet eth0";
        assert_eq!(session.status(), (undone, true));
        assert_eq!(session.helper().calls(), [APPLY, "Revert"]);
        assert_eq!(profile(&session), None);
        assert_eq!(shown(&mut session), Profile::default());
    }
}

/// Without a cable, the rest of a profile is in use, but does nothing yet.
#[tokio::test]
async fn a_link_without_a_cable_can_have_a_mode() {
    let setup = Setup {
        has_cable: false,
        ..Setup::default()
    };
    let mut session = Session::with_ethernet(setup, Script::default()).await;

    let question = save_until_asked(&mut session, STRICT).await;
    let doubt = "DoT not confirmed: eth0 has no DNS servers yet";
    assert_eq!(question.doubts, [doubt]);
    answer(&mut session, KeyCode::Char('y')).await;

    let kept = format!("Error: {doubt}. Ethernet eth0, profile kept");
    assert_eq!(session.status(), (kept.as_str(), true));
    assert_eq!(shown(&mut session), STRICT.profile());
}

/// resolved would take the mode, but netui could not undo it.
#[tokio::test]
async fn a_link_that_networkd_does_not_manage_gets_no_profile_at_all() {
    for settings in [EVERYTHING, SERVERS, STRICT, OFF, DEFAULTS] {
        let setup = Setup {
            managed: false,
            ..Setup::default()
        };
        let mut session = Session::with_ethernet(setup, Script::default()).await;

        save(&mut session, settings).await;

        let refused = "Error: Profile of eth0 not applied: systemd-networkd does not manage \
                       eth0, so netui cannot apply a profile there";
        assert_eq!(session.status(), (refused, true));
        assert_eq!(session.last_log(), refused);
        assert!(session.helper().calls().is_empty());
        assert!(session.dns.calls().is_empty());
        assert_eq!(session.dns.mode_in_use(), "opportunistic");
        assert_eq!(shown(&mut session), Profile::default());
    }

    let setup = Setup {
        networkd_runs: false,
        ..Setup::default()
    };
    let mut session = Session::with_ethernet(setup, Script::default()).await;
    save(&mut session, STRICT).await;
    let refused = "Error: Profile of eth0 not applied: systemd-networkd is unavailable";
    assert_eq!(session.status(), (refused, true));
    assert!(session.dns.calls().is_empty());
}

#[tokio::test]
async fn a_profile_that_the_helper_does_not_apply_leaves_the_one_before() {
    let cases = [
        (
            Script {
                polkit: Polkit::Denies,
                ..Script::default()
            },
            "Not authorized: polkit does not allow it",
        ),
        (
            Script {
                apply: Reply::Fails("Another change has not been kept or undone yet"),
                ..Script::default()
            },
            "Another change has not been kept or undone yet",
        ),
        // It was applied, but netui cannot know.
        (
            Script {
                apply: Reply::WorksSilently,
                ..Script::default()
            },
            "timed out: netui-helper did not answer",
        ),
    ];
    for (script, reason) in cases {
        let mut session = managed(Script::default()).await;
        save_and_keep(&mut session, SERVERS).await;
        session.helper().change(|now| *now = script);

        save(&mut session, EVERYTHING).await;

        let refused = format!("Error: Profile of eth0 not applied: {reason}");
        assert_eq!(session.status(), (refused.as_str(), true));
        assert_eq!(profile(&session), Some(SERVERS.profile()));
        assert_eq!(shown(&mut session), SERVERS.profile());
    }

    let mut session = Session::with_ethernet(Setup::default(), None).await;
    save(&mut session, STRICT).await;
    let refused = "Error: Profile of eth0 not applied: netui-helper is not installed";
    assert_eq!(session.status(), (refused, true));
    assert_eq!(shown(&mut session), Profile::default());
}

#[tokio::test]
async fn escape_cancels_and_undoes() {
    // While polkit asks for a password.
    let mut session = managed(Script {
        polkit: Polkit::Waits,
        ..Script::default()
    })
    .await;
    session.save("eth0", EVERYTHING);
    soon("polkit asks", || session.helper().is_asking()).await;
    answer(&mut session, KeyCode::Esc).await;
    let canceled = "Applying the profile of eth0 canceled";
    assert_eq!(session.status(), (canceled, false));
    assert!(!session.helper().is_asking());
    assert_eq!(profile(&session), None);
    assert_eq!(shown(&mut session), Profile::default());

    // While the profile is checked.
    let setup = Setup {
        address_state: "configuring",
        ..Setup::default()
    };
    let mut session = Session::with_ethernet(setup, Script::default()).await;
    session.save("eth0", EVERYTHING);
    session
        .apply_until(|event| {
            matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("Checking"))
        })
        .await;
    let checking = "Checking the profile. Ethernet eth0";
    assert_eq!(session.status(), (checking, false));
    answer(&mut session, KeyCode::Esc).await;
    let undone = "Profile undone. Ethernet eth0";
    assert_eq!(session.status(), (undone, false));
    assert_eq!(profile(&session), None);
    assert_eq!(shown(&mut session), Profile::default());
}

#[tokio::test]
async fn quitting_undoes_the_profile() {
    let mut session = managed(Script::default()).await;
    save_until_asked(&mut session, EVERYTHING).await;

    let control_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    handle_terminal_event(&mut session.app, Event::Key(control_c));
    assert!(session.app.should_quit());
    session.app = App::new(session.app.bus());

    soon("the helper undoes it", || !session.helper().has_trial()).await;
    assert_eq!(profile(&session), None);
}

#[tokio::test]
async fn only_a_confirmed_answer_counts_as_kept() {
    for (keep, reason) in [
        (
            Reply::Fails("No space left"),
            "Profile not kept: No space left",
        ),
        (
            Reply::Crashes,
            "Not confirmed that the profile was kept: netui-helper ended without an answer",
        ),
    ] {
        let mut session = managed(Script {
            keep,
            ..Script::default()
        })
        .await;

        save_and_keep(&mut session, EVERYTHING).await;

        let status = format!("Error: {reason}. Ethernet eth0");
        assert_eq!(session.status(), (status.as_str(), true));
        assert_eq!(shown(&mut session), Profile::default());

        // netui does not rely on it later.
        session.helper().change(|script| script.keep = Reply::Works);
        save_and_keep(&mut session, EVERYTHING).await;
        assert_eq!(session.status(), (KEPT, false));
    }
}

/// Then it is not known what the link uses, also if the profile before was kept.
#[tokio::test]
async fn after_a_problem_with_undoing_the_kept_profile_is_applied_again() {
    let silent = Script {
        apply: Reply::WorksSilently,
        ..Script::default()
    };
    for script in [Script::default(), silent] {
        let mut session = managed(Script::default()).await;
        save_and_keep(&mut session, STRICT).await;
        let is_asked = script.apply == Reply::Works;
        session.helper().change(|now| {
            *now = Script {
                revert: Reply::Crashes,
                ..script
            };
        });
        session.save("eth0", OFF);
        if is_asked {
            session.until_asked().await;
            session.press(KeyCode::Char('n'));
        }
        until_action_ends(&mut session).await;
        let problem =
            "Not confirmed that the profile was undone: netui-helper ended without an answer";
        let (status, is_error) = session.status();
        assert!(is_error && status.contains(problem), "{status}");
        assert_eq!(shown(&mut session), STRICT.profile());

        session.helper().change(|now| *now = Script::default());
        save_and_keep(&mut session, STRICT).await;
        let kept = "Ethernet eth0, DoT strict kept on eth0";
        assert_eq!(session.status(), (kept, false));
    }
}

/// The helper undoes what it does not keep, but it can fail, and netui does not hear of that.
#[tokio::test]
async fn after_a_profile_that_was_not_kept_the_defaults_are_applied_again() {
    let mut session = managed(Script::default()).await;
    save_and_keep(&mut session, SERVERS).await;
    save_and_keep(&mut session, DEFAULTS).await;
    session.helper().change(|script| {
        script.keep = Reply::Fails("No space left");
        script.cannot_undo = true;
    });
    save_and_keep(&mut session, STRICT).await;
    let not_kept = "Error: Profile not kept: No space left. Ethernet eth0";
    assert_eq!(session.status(), (not_kept, true));
    assert_eq!(profile(&session), Some(STRICT.profile()));

    session.helper().change(|now| *now = Script::default());
    save_and_keep(&mut session, DEFAULTS).await;

    assert_eq!(profile(&session), Some(Profile::default()));
    assert_eq!(session.dns.mode_in_use(), "opportunistic");
}

/// The same for a profile that the helper has taken back because something else went wrong.
#[tokio::test]
async fn after_an_error_of_the_helper_the_defaults_are_applied_again() {
    for has_kept_defaults in [true, false] {
        let mut session = managed(Script::default()).await;
        if has_kept_defaults {
            save_and_keep(&mut session, SERVERS).await;
            save_and_keep(&mut session, DEFAULTS).await;
        }
        session.helper().change(|script| {
            script.apply = Reply::Fails("systemd-networkd did not answer");
            script.cannot_undo = true;
        });
        save(&mut session, STRICT).await;
        let refused = "Error: Profile of eth0 not applied: systemd-networkd did not answer";
        assert_eq!(session.status(), (refused, true));
        assert_eq!(profile(&session), Some(STRICT.profile()));
        if !has_kept_defaults {
            // The file is gone, but networkd has not noticed.
            let (_, directory) = session.private.location();
            let file = directory.join("run/00-netui-ether-eth0.network");
            std::fs::remove_file(file).expect("a file");
        }

        session.helper().change(|now| *now = Script::default());
        save_and_keep(&mut session, DEFAULTS).await;

        assert_eq!(profile(&session), Some(Profile::default()));
        assert_eq!(session.dns.mode_in_use(), "opportunistic");
    }
}

/// Nothing was sent to the helper then, so what was kept is still in use.
#[tokio::test]
async fn a_refusal_of_netui_itself_leaves_the_kept_profile_known() {
    let mut session = managed(Script::default()).await;
    save_and_keep(&mut session, SERVERS).await;
    session.dns.change(|setup| setup.managed = false);
    save(&mut session, OFF).await;
    assert!(session.app.status_is_error());
    session.dns.change(|setup| setup.managed = true);

    save(&mut session, SERVERS).await;

    let in_use = "Ethernet eth0, DNS 9.9.9.9 in use on eth0";
    assert_eq!(session.status(), (in_use, false));
    assert_eq!(session.helper().calls(), [APPLY, "Keep"]);
}

#[tokio::test]
async fn saved_defaults_replace_a_profile_also_after_a_restart() {
    for is_restarted in [false, true] {
        let mut session = managed(Script::default()).await;
        save_and_keep(&mut session, EVERYTHING).await;
        if is_restarted {
            session.restart();
        }

        let question = save_until_asked(&mut session, DEFAULTS).await;
        assert_eq!(question.settings, "the default settings");
        answer(&mut session, KeyCode::Char('n')).await;
        assert_eq!(profile(&session), Some(EVERYTHING.profile()));

        save_and_keep(&mut session, DEFAULTS).await;
        let kept = "Ethernet eth0, the default settings kept on eth0";
        assert_eq!(session.status(), (kept, false));
        assert_eq!(profile(&session), Some(Profile::default()));
        assert_eq!(shown(&mut session), Profile::default());
    }
}

/// Nobody should have to type a password for nothing.
#[tokio::test]
async fn saved_defaults_change_nothing_if_there_is_no_profile() {
    let mut session = managed(Script::default()).await;

    save(&mut session, DEFAULTS).await;

    let nothing = "Nothing to change, eth0 has no profile";
    assert_eq!(session.status(), (nothing, false));
    assert!(session.helper().calls().is_empty());
}

/// The text fields of a static address stay, as on Wi-Fi.
#[tokio::test]
async fn a_kept_profile_is_shown_as_it_was_typed() {
    let mut session = managed(Script::default()).await;
    save_and_keep(&mut session, EVERYTHING).await;
    session.app.begin_config_edit().expect("a row");
    session.press(KeyCode::Right);
    session.press(KeyCode::Enter);
    session.until_asked().await;
    answer(&mut session, KeyCode::Char('y')).await;

    session.app.begin_config_edit().expect("a row");
    let config = session.app.edit_config();
    assert_eq!(config.ipv4_method, Ipv4Method::Dhcp);
    assert_eq!(config.ip_address, "192.0.2.10/24");
}
