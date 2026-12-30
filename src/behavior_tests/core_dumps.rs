//! netui leaves no core dump, which could have a passphrase in it.
//!
//! `main` sees to that for the whole process, so it runs in another one here, on a terminal of its
//! own and a private bus. No test crashes it: the system would store the core dump if one failed.

use std::{
    fs::{self, File},
    io::{Read, Write},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use rustix::{
    process::dumpable_behavior,
    pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt},
};

use super::{mock_bus::PrivateBus, unkept::wait_for};

const IS_PART_OF_TEST: &str = "NETUI_TEST_MAIN";
const ENTER_SCREEN: &str = "\x1b[?1049h";

/// Not a test. [`netui_cannot_leave_a_core_dump`] starts it in another process.
#[test]
#[ignore = "part of another test"]
fn main_in_a_process_of_its_own() {
    if std::env::var_os(IS_PART_OF_TEST).is_none() {
        return;
    }
    crate::main().expect("netui ends without an error");

    eprintln!("core dumps: {:?}", dumpable_behavior());
    // Most of the other files that such a process has in /proc are for root only.
    fs::read_to_string("/proc/net/arp").expect("the file that netui checks a gateway with");
}

/// A new terminal: the side that shows it, and the side for netui.
pub fn open_terminal() -> (File, File) {
    // Not to become the terminal of the test itself, which netui must not touch.
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let screen = File::from(openpt(flags).expect("a terminal"));
    unlockpt(&screen).expect("a terminal");
    let terminal = File::from(ioctl_tiocgptpeer(&screen, flags).expect("a terminal"));
    (screen, terminal)
}

#[tokio::test]
async fn netui_cannot_leave_a_core_dump() {
    let private = PrivateBus::start();
    let (address, directory) = private.location();
    let (mut screen, terminal) = open_terminal();
    let netui = Command::new(std::env::current_exe().expect("the test program"))
        .args(["behavior_tests::core_dumps::main_in_a_process_of_its_own"])
        .args(["--exact", "--ignored", "--nocapture"])
        .env(IS_PART_OF_TEST, "1")
        .env("DBUS_SYSTEM_BUS_ADDRESS", address)
        .env("XDG_RUNTIME_DIR", directory)
        .stdin(terminal.try_clone().expect("a terminal"))
        .stdout(terminal)
        .stderr(Stdio::piped())
        .spawn()
        .expect("another netui");

    // Reads to the end, or netui would wait for room to draw.
    let mut output = screen.try_clone().expect("the screen");
    let (entered, is_entered) = mpsc::channel();
    thread::spawn(move || {
        let (mut shown, mut chunk) = (Vec::new(), [0; 4096]);
        while let Ok(length @ 1..) = output.read(&mut chunk) {
            shown.extend_from_slice(&chunk[..length]);
            if String::from_utf8_lossy(&shown).contains(ENTER_SCREEN) {
                let _ = entered.send(());
            }
        }
    });
    let is_running = is_entered.recv_timeout(Duration::from_secs(10)).is_ok();
    // Fails if netui is gone already. The assertions below say why.
    let _ = screen.write_all(b"q");

    let (status, said) = wait_for(netui).await;
    assert!(is_running && status.success(), "{said}");
    assert!(said.contains("core dumps: Ok(NotDumpable)"), "{said}");
}
