//! The terminal goes away while a DoT mode is on trial. netui has to end, and undo the mode.
//!
//! The kernel sends SIGHUP only if it was the controlling terminal of netui. So netui runs in
//! another process here, on a terminal of its own, with and without that.

use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::process::ExitStatusExt},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use rustix::{
    process::{ioctl_tiocsctty, setsid},
    termios::{Winsize, tcsetwinsize},
};
use signal_hook::consts::SIGHUP;

use super::{
    core_dumps::open_terminal,
    mock_bus::{dns::Polkit, iwd::network},
    session::{Session, TIMEOUTS},
    unkept::{GLOBAL, unmanaged, wait_for},
};
use crate::{
    backend::bus::{Bus, Timeouts},
    run, runtime,
};

const BUS: &str = "NETUI_TEST_HANGUP_BUS";
const DIRECTORY: &str = "NETUI_TEST_HANGUP_DIRECTORY";
const IS_CONTROLLED: &str = "NETUI_TEST_HANGUP_CONTROLLED";

/// Not a test. The tests below start it in another process.
#[test]
#[ignore = "part of other tests"]
fn netui_on_a_terminal_of_its_own() {
    let Ok(address) = std::env::var(BUS) else {
        return;
    };
    let directory = std::env::var(DIRECTORY).expect("the directory of the test");
    if std::env::var_os(IS_CONTROLLED).is_some() {
        setsid().expect("a session of its own");
        ioctl_tiocsctty(std::io::stdin()).expect("a controlling terminal");
    }
    let patient = Timeouts {
        keep: Duration::from_secs(60),
        ..TIMEOUTS
    };
    let bus = Bus::at(&address, directory.into(), patient);

    let result = runtime().expect("a runtime").block_on(run(bus, Ok(())));

    eprintln!("netui has ended by itself: {result:?}");
}

/// Another netui, and its screen. It draws to `output` instead if there is one.
pub fn start_netui(
    session: &Session,
    is_controlled: bool,
    output: Option<OwnedFd>,
) -> (Child, File) {
    let (address, directory) = session.private.location();
    let (screen, terminal) = open_terminal();
    let size = Winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&screen, size).expect("a size");
    let mut command = Command::new(std::env::current_exe().expect("the test program"));
    command
        .arg("behavior_tests::hangup::netui_on_a_terminal_of_its_own")
        .args(["--exact", "--ignored", "--nocapture"])
        .env(BUS, address)
        .env(DIRECTORY, directory)
        .stdin(terminal.try_clone().expect("a terminal"))
        .stdout(output.unwrap_or_else(|| terminal.into()))
        .stderr(Stdio::piped());
    if is_controlled {
        command.env(IS_CONTROLLED, "1");
    }
    // Dropping the command closes the other side of the terminal, which must be open only there.
    (command.spawn().expect("another netui"), screen)
}

/// Another netui that asks whether to keep a mode, and its screen.
async fn start_asking(session: &Session, is_controlled: bool) -> (Child, File) {
    let (netui, mut screen) = start_netui(session, is_controlled, None);
    let (asked, is_asked) = mpsc::channel();
    thread::spawn(move || {
        read_until(&mut screen, "eduroam");
        screen.write_all(b"\r").expect("a key");
        // In the question.
        read_until(&mut screen, "Undone");
        let _ = asked.send(screen);
    });
    let screen = tokio::task::spawn_blocking(move || {
        is_asked
            .recv_timeout(Duration::from_secs(10))
            .expect("the question")
    });
    (netui, screen.await.expect("the question"))
}

fn read_until(screen: &mut File, text: &str) {
    let (mut shown, mut chunk) = (Vec::new(), [0; 4096]);
    while !String::from_utf8_lossy(&shown).contains(text) {
        let length = screen.read(&mut chunk).expect("a running netui");
        shown.extend_from_slice(&chunk[..length]);
    }
}

/// The mode of `eduroam` is Off without a saved profile.
pub async fn session() -> Session {
    let networks = vec![network("eduroam", "psk", -4000).known()];
    Session::with_networks(unmanaged(), None, networks).await
}

#[tokio::test]
async fn netui_ends_and_undoes_the_mode_without_a_signal() {
    let session = session().await;
    let (netui, screen) = start_asking(&session, false).await;
    assert_eq!(session.dns.mode_in_use(), "no");

    let closed = Instant::now();
    drop(screen);
    let (status, said) = wait_for(netui).await;

    assert!(closed.elapsed() < Duration::from_secs(2), "{said}");
    assert_eq!(status.signal(), Some(SIGHUP), "{said}");
    assert_eq!(session.dns.calls(), [r#"resolved "no""#, r#"resolved """#]);
    assert_eq!(session.dns.mode_in_use(), GLOBAL);
    assert_eq!(session.private.read("markers/unkept-dot-wlan3"), "");
}

/// netui notices the missing terminal as well then.
#[tokio::test]
async fn a_password_is_asked_for_once_if_there_is_a_signal_too() {
    let session = session().await;
    let (netui, screen) = start_asking(&session, true).await;
    session.dns.set_polkit(Polkit::Waits);

    drop(screen);
    let (status, said) = wait_for(netui).await;

    assert_eq!(session.dns.calls(), [r#"resolved "no""#, r#"resolved """#]);
    assert_eq!(status.signal(), Some(SIGHUP), "{said}");
}
