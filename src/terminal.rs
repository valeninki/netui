//! Terminal setup, and putting the terminal back however netui ends.

use std::{
    fs::File,
    io::{self, IsTerminal, Write},
    os::fd::{AsFd, OwnedFd},
    panic, process,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use crossterm::{
    cursor, execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    iterator::Signals,
    low_level::{emulate_default_handler, raise},
};

use crate::text::sanitize;

type Tui = Terminal<CrosstermBackend<io::Stdout>>;

/// Set from the attempt to enter the alternate screen until it is left.
static SCREEN_ENTERED: AtomicBool = AtomicBool::new(false);

/// How long a signal waits for the terminal before netui goes on without it.
const TERMINAL_TIMEOUT: Duration = Duration::from_secs(1);

/// Restores the terminal when dropped.
pub struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        let _ = restore();
    }
}

/// Makes panics, SIGINT, SIGTERM and SIGHUP restore the terminal, and call `undo` before netui
/// ends. Call before [`enter`].
///
/// `undo` must not take forever, and returns what the user has to know.
pub fn handle_panics_and_signals(
    undo: impl Fn() -> Option<String> + Send + Sync + 'static,
) -> io::Result<()> {
    let undo = Arc::new(undo);
    let undo_after_panic = undo.clone();
    let print_panic = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        // Held until the process ends, so that no other thread draws over the message.
        let _stdout = io::stdout().lock();
        let _ = restore();
        print_panic(info);
        if let Some(text) = undo_after_panic() {
            print_last_words(&text);
        }
        // Tokio would catch a panic in a task, and netui would go on running on the
        // restored terminal.
        process::exit(101);
    }));

    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    // A thread of its own, not the event loop, because reading a terminal that has hung up
    // never returns.
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut is_ending = false;
            for signal in signals.forever() {
                if !is_ending {
                    is_ending = true;
                    let undo = undo.clone();
                    thread::spawn(move || end_by_signal(signal, &*undo));
                } else if signal == SIGINT {
                    // Ctrl-C on the restored terminal, by someone who does not want to wait.
                    // The others can come more than once by themselves, for example if a
                    // terminal is closed.
                    let _ = emulate_default_handler(signal);
                }
            }
        })?;
    Ok(())
}

/// Restores the terminal and undoes what must not stay, then ends netui as the signal would have
/// without a handler.
fn end_by_signal(signal: i32, undo: &dyn Fn() -> Option<String>) {
    // A terminal that takes no more output must not keep netui alive. Raw mode can
    // still be turned off then, as that writes nothing to it.
    let is_restored = finishes_in_time(|done| {
        // Held until the process ends, so that nothing is drawn after the restore.
        let _stdout = io::stdout().lock();
        let _ = restore();
        let _ = done.send(());
        loop {
            thread::park();
        }
    });
    if !is_restored {
        let _ = disable_raw_mode();
    }

    if let Some(text) = undo() {
        finishes_in_time(move |done| {
            print_last_words(&text);
            let _ = done.send(());
        });
    }
    let _ = emulate_default_handler(signal);
}

/// Runs `work`, which can hang because it writes to the terminal, in a thread of its own.
/// Returns whether it was done within [`TERMINAL_TIMEOUT`].
fn finishes_in_time(work: impl FnOnce(mpsc::Sender<()>) + Send + 'static) -> bool {
    let (done, is_done) = mpsc::channel();
    thread::spawn(move || work(done));
    is_done.recv_timeout(TERMINAL_TIMEOUT).is_ok()
}

/// Prints a message once the terminal is restored.
pub fn print_last_words(text: &str) {
    // Not `eprintln`, which panics if the terminal is gone.
    let _ = writeln!(io::stderr(), "netui: {}", sanitize(text));
}

/// Sets up the terminal. If a step fails, the earlier ones are undone.
pub fn enter() -> io::Result<(RestoreGuard, Tui)> {
    // Held so that a signal waits for the setup to finish before undoing it.
    let _stdout = io::stdout().lock();
    // Created first, so that returning early drops it.
    let guard = RestoreGuard;

    enable_raw_mode()?;
    SCREEN_ENTERED.store(true, Ordering::SeqCst);
    execute!(io::stdout(), EnterAlternateScreen)?;
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    Ok((guard, terminal))
}

/// The terminal that crossterm reads keys from.
pub struct Input(OwnedFd);

impl Input {
    /// Chooses it as crossterm does.
    pub fn open() -> io::Result<Self> {
        let stdin = io::stdin();
        let file = if stdin.is_terminal() {
            stdin.as_fd().try_clone_to_owned()?
        } else {
            File::options()
                .read(true)
                .write(true)
                .open("/dev/tty")?
                .into()
        };
        Ok(Self(file))
    }

    /// Ends netui as SIGHUP does if the terminal is gone, and does not return then. crossterm would
    /// read forever, and the kernel only sends SIGHUP if it was the controlling terminal. If it
    /// does, there are two signals, and [`handle_panics_and_signals`] ignores the second.
    pub fn end_if_gone(&self) -> io::Result<()> {
        if self.is_gone() {
            raise(SIGHUP)?;
            loop {
                thread::park();
            }
        }
        Ok(())
    }

    fn is_gone(&self) -> bool {
        // The kernel always reports a hangup, whatever is asked for.
        let mut input = [PollFd::new(&self.0, PollFlags::empty())];
        // An error says nothing about the terminal, so it must not end netui.
        poll(&mut input, Some(&Timespec::default())).is_ok()
            && input[0].revents().contains(PollFlags::HUP)
    }
}

/// Undoes [`enter`]. Safe to call twice, or after only a part of it.
pub fn restore() -> io::Result<()> {
    let raw_mode_result = disable_raw_mode();
    let screen_result = if SCREEN_ENTERED.swap(false, Ordering::SeqCst) {
        execute!(io::stdout(), LeaveAlternateScreen, cursor::Show)
    } else {
        Ok(())
    };

    raw_mode_result.and(screen_result)
}
