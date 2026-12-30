//! Settings that the user has kept. On a link that networkd does not manage, a DNS-over-TLS mode
//! goes on after netui has ended, but it is only for its own network. And netui must not say that
//! something is kept or in use because it was a moment ago. Everything runs on a private bus.

use std::time::Duration;

use crossterm::event::KeyCode;
use signal_hook::consts::SIGKILL;

use super::{
    mock_bus::{
        dns::{OWN_FILE, Polkit, Setup},
        helper::Script,
    },
    session::{DEFAULTS, EVERYTHING, STRICT, Session, soon},
    unkept::{GLOBAL, OFF, someone_sets, start_netui, unmanaged, wait_for},
};
use crate::event::BackendEvent;

const RESET: (&str, bool) = ("Connected to cafe, DoT reset to default on wlan3", false);
const FILE: &str = "markers/kept-dot-wlan3";

/// `home` was used with Off, which was kept, and then netui was started again.
async fn kept_before_a_restart() -> Session {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_and_keep("home").await;
    session.restart();
    session
}

// ---------------------------------------------------------------------------
// Only for its own network
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_kept_mode_does_not_apply_to_other_networks_after_a_restart() {
    let mut session = kept_before_a_restart().await;

    session.connect("cafe").await;

    assert_eq!(session.status(), RESET);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(session.private.read(FILE), "");
    // Only once.
    let calls = session.dns.calls().len();
    session.restart();
    session.connect("home").await;
    assert_eq!(session.status(), ("Connected to home", false));
    session.restart();
    session.connect("cafe").await;
    assert_eq!(session.status(), ("Connected to cafe", false));
    assert_eq!(session.dns.calls().len(), calls);
}

/// This time it was set again without a question.
#[tokio::test]
async fn a_mode_that_was_set_again_does_not_apply_to_others_either() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_and_keep("home").await;
    session.connect("cafe").await;
    session.connect("home").await;
    let in_use = "Connected to home, DoT off in use on wlan3";
    assert_eq!(session.status(), (in_use, false));
    session.restart();

    session.connect("cafe").await;

    assert_eq!(session.status(), RESET);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[tokio::test]
async fn leaving_eduroam_resets_the_mode_after_a_restart_too() {
    let mut session = Session::start(unmanaged(), None).await;
    session.connect_and_keep("eduroam").await;
    session.restart();

    session.disconnect("eduroam").await;

    let reset = "Disconnected from eduroam, DoT reset to default on wlan3";
    assert_eq!(session.status(), (reset, false));
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}

#[tokio::test]
async fn a_mode_that_cannot_be_reset_after_a_restart_is_an_error() {
    let mut session = kept_before_a_restart().await;
    session.dns.set_polkit(Polkit::Denies);

    session.connect("cafe").await;
    let shown = "DoT not reset to default: authorization denied or polkit not running. Connected \
                 to cafe";
    assert_eq!(session.status(), (shown, true));
    assert_eq!(session.dns.mode_in_use(), "no");

    // The next netui still knows about it.
    session.dns.set_polkit(Polkit::Allows);
    session.restart();
    session.connect("cafe").await;
    assert_eq!(session.status(), RESET);
}

/// After an undo, the mode that was kept before is back. It is still netui's.
#[tokio::test]
async fn a_kept_mode_is_still_known_after_undoing_a_change() {
    let mut session = kept_before_a_restart().await;
    session.save("home", STRICT);
    session.connect_until_asked("home").await;
    session.undo().await;
    assert_eq!(session.dns.mode_in_use(), "no");

    session.connect("cafe").await;
    assert_eq!(session.status(), RESET);

    // For another network, undoing does not bring it back.
    let mut session = kept_before_a_restart().await;
    session.save("cafe", STRICT);
    session.connect_until_asked("cafe").await;
    session.undo().await;
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(session.private.read(FILE), "");

    // Refused, so nothing has changed.
    let mut session = kept_before_a_restart().await;
    session.dns.set_polkit(Polkit::Denies);
    session.save("home", STRICT);
    session.connect("home").await;
    assert_eq!(session.dns.mode_in_use(), "no");
    session.dns.set_polkit(Polkit::Allows);
    session.restart();
    session.connect("cafe").await;
    assert_eq!(session.status(), RESET);
}

#[tokio::test]
async fn a_kept_mode_is_still_known_after_a_crash() {
    let mut session = Session::start(unmanaged(), None).await;
    session.connect_and_keep("eduroam").await;
    // Another netui puts the mode of eduroam on trial, and is killed.
    wait_for(start_netui(&session, &SIGKILL.to_string())).await;
    session.restart();
    session.clean_up().await;
    assert_eq!(session.dns.mode_in_use(), "no");

    session.connect("cafe").await;

    assert_eq!(session.status(), RESET);
}

/// The mode of `home` was reset for `cafe`, so only the marker of the trial tells the next netui
/// that it was kept.
#[tokio::test]
async fn a_kept_mode_that_was_reset_is_known_after_a_crash_too() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_and_keep("home").await;
    session.connect("cafe").await;
    assert_eq!(session.private.read(FILE), "");
    session.save("home", STRICT);
    session.connect_until_asked("home").await;
    // Its task ends without undoing anything, as if netui was killed.
    let adapter = session.network("home").objects.adapter;
    let nothing = tokio::spawn(async {}).abort_handle();
    session.app.replace_adapter_task(adapter, nothing);
    tokio::time::sleep(Duration::from_millis(100)).await;
    session.restart();
    session.clean_up().await;
    assert_eq!(session.dns.mode_in_use(), "no");

    session.connect("cafe").await;

    assert_eq!(session.status(), RESET);
}

#[tokio::test]
async fn a_reset_that_has_no_effect_is_an_error_and_is_tried_again() {
    let mut session = kept_before_a_restart().await;
    session.dns.change(|setup| setup.ignores_modes = true);

    session.connect("cafe").await;

    let shown = "DoT not reset to default: systemd-resolved uses the mode \"no\" instead. \
                 Connected to cafe";
    assert_eq!(session.status(), (shown, true));
    session.dns.change(|setup| setup.ignores_modes = false);
    session.restart();
    session.connect("cafe").await;
    assert_eq!(session.status(), RESET);
}

/// Then it is not netui's any more.
#[tokio::test]
async fn a_mode_that_someone_else_has_set_since_is_left_alone() {
    let mut session = kept_before_a_restart().await;
    someone_sets(&session.private, "yes").await;
    session.connect("cafe").await;
    assert_eq!(session.status(), ("Connected to cafe", false));
    assert_eq!(session.dns.mode_in_use(), "yes");

    // The adapter was plugged in again.
    let mut session = kept_before_a_restart().await;
    session.private.write("net/wlan3/ifindex", "4\n");
    let calls = session.dns.calls().len();
    session.connect("cafe").await;
    assert_eq!(session.status(), ("Connected to cafe", false));
    assert_eq!(session.dns.calls().len(), calls);
}

/// The defaults of `cafe` are no change to be asked about, because the mode is that of `home`.
#[tokio::test]
async fn saved_defaults_replace_the_mode_of_another_network_without_a_question() {
    let mut session = kept_before_a_restart().await;
    session.save("cafe", DEFAULTS);

    session.connect("cafe").await;

    assert_eq!(session.status(), RESET);
}

// ---------------------------------------------------------------------------
// Only what is true at that moment
// ---------------------------------------------------------------------------

const LOST: &str = "Error: Profile undone: systemd-resolved uses the mode \"opportunistic\" \
                    instead. Connected to home";

/// The connection has dropped, and iwd has reverted the link.
#[tokio::test]
async fn a_mode_that_is_gone_is_not_reported_as_kept() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;
    someone_sets(&session.private, "").await;
    let calls = session.dns.calls().len();

    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;

    assert_eq!(session.status(), (LOST, true));
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    // Nobody has to type a password to undo what is gone.
    assert_eq!(session.dns.calls().len(), calls);
    assert_eq!(session.private.read(FILE), "");
    // It was not kept, so it is asked about again.
    session.connect_and_keep("home").await;
    let kept = "Connected to home, DoT off kept on wlan3";
    assert_eq!(session.status(), (kept, false));
}

#[tokio::test]
async fn the_mode_that_was_kept_before_is_back_if_a_new_one_is_gone() {
    let mut session = Session::with_home(unmanaged(), None, STRICT).await;
    session.connect_and_keep("home").await;
    session.save("home", OFF);
    session.connect_until_asked("home").await;
    someone_sets(&session.private, "").await;

    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;

    assert_eq!(session.status(), (LOST, true));
    assert_eq!(session.dns.mode_in_use(), "yes");
}

/// netui waits for DHCP before it can tell whether the mode has an effect.
#[tokio::test]
async fn a_kept_mode_that_is_gone_after_the_check_is_not_reported_as_in_use() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_and_keep("home").await;
    session.connect("cafe").await;
    session.dns.change(|setup| setup.servers_after = None);

    session.start_connection("home");
    soon("the mode is set", || session.dns.mode_in_use() == "no").await;
    // Until it has lasted long enough.
    tokio::time::sleep(Duration::from_millis(350)).await;
    someone_sets(&session.private, "").await;
    session.until_action_ends().await;

    let shown = "Error: DoT not turned off: systemd-resolved uses the mode \"opportunistic\" \
                 instead. Connected to home";
    assert_eq!(session.status(), (shown, true));
}

#[tokio::test]
async fn a_kept_profile_is_not_reported_as_in_use_if_it_is_not() {
    let other_file = |session: &Session| {
        session
            .dns
            .change(|setup| setup.earlier_file = Some(OWN_FILE));
    };
    let reason = format!("systemd-networkd uses {OWN_FILE} instead. Connected to home");

    // Since the question. The user wants it, and the helper has kept it.
    let mut session = Session::with_home(Setup::default(), Script::default(), EVERYTHING).await;
    session.connect_until_asked("home").await;
    other_file(&session);
    session.press(KeyCode::Char('y'));
    session.until_action_ends().await;
    let shown = format!("Error: Profile kept, but not in use: {reason}");
    assert_eq!(session.status(), (shown.as_str(), true));
    assert_eq!(session.profile_of("home"), Some(EVERYTHING.profile()));

    // While netui waits for the gateway to answer.
    let mut session = Session::with_home(Setup::default(), Script::default(), EVERYTHING).await;
    session.connect_and_keep("home").await;
    session.disconnect("home").await;
    session.private.set_reachable(&[]);
    session.start_connection("home");
    session
        .apply_until(|event| {
            matches!(event, BackendEvent::ActionProgress(text) if text.starts_with("Checking"))
        })
        .await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    other_file(&session);
    session.until_action_ends().await;
    let shown = format!("Error: Profile not in use: {reason}");
    assert_eq!(session.status(), (shown.as_str(), true));
}

/// For example, a VPN has started while netui asked.
#[tokio::test]
async fn a_profile_that_loses_its_effect_before_the_answer_is_warned_about() {
    let elsewhere = "Domains=~. sends all lookups to global DNS servers";
    for managed in [true, false] {
        for (settings, doubt) in [
            (OFF, "No effect: DoT mode of wlan3. "),
            (STRICT, "DoT not confirmed: "),
        ] {
            let setup = Setup {
                managed,
                ..Setup::default()
            };
            let mut session = Session::with_home(setup, Script::default(), settings).await;
            let question = session.connect_until_asked("home").await;
            assert!(question.doubts.is_empty());
            session.dns.change(|setup| {
                setup.global_server = Some(0);
                setup.every_name = &[0];
            });

            session.press(KeyCode::Char('y'));
            session.until_action_ends().await;

            let shown = format!("Error: {doubt}{elsewhere}. Connected to home, profile kept");
            assert_eq!(session.status(), (shown.as_str(), true));
        }
    }
}

#[tokio::test]
async fn an_undo_that_has_no_effect_is_not_reported_as_done() {
    let mut session = Session::with_home(unmanaged(), None, OFF).await;
    session.connect_until_asked("home").await;
    session.dns.change(|setup| setup.ignores_modes = true);

    session.undo().await;

    let shown = "Error: Not confirmed that the profile was undone: systemd-resolved uses the mode \
                 \"no\" instead. Connected to home";
    assert_eq!(session.status(), (shown, true));
    // The next netui tries again.
    session.dns.change(|setup| setup.ignores_modes = false);
    session.restart();
    session.clean_up().await;
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
}
