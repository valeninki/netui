//! Terminal setup, and putting the terminal back however netui ends.

use std::{
    io, panic, process,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use crossterm::{
    cursor, execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    iterator::Signals,
    low_level::emulate_default_handler,
};

pub type Tui = Terminal<CrosstermBackend<io::Stdout>>;

/// Set from the attempt to enter the alternate screen until it is left.
static SCREEN_ENTERED: AtomicBool = AtomicBool::new(false);

/// How long a signal waits for the terminal to be restored before netui ends anyway.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(1);

/// Restores the terminal when dropped.
pub struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        let _ = restore();
    }
}

/// Makes panics, SIGINT, SIGTERM and SIGHUP restore the terminal. Call before [`enter`].
pub fn handle_panics_and_signals() -> io::Result<()> {
    let print_panic = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        // Held until the process ends, so that no other thread draws over the message.
        let _stdout = io::stdout().lock();
        let _ = restore();
        print_panic(info);
        // Tokio would catch a panic in a task, and netui would go on running on the
        // restored terminal.
        process::exit(101);
    }));

    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    // A thread of its own, not the event loop: startup does not read events, and reading
    // a terminal that has hung up never returns.
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            if let Some(signal) = signals.forever().next() {
                end_by_signal(signal);
            }
        })?;
    Ok(())
}

/// Restores the terminal, then ends netui as the signal would have without a handler.
fn end_by_signal(signal: i32) {
    // A terminal that takes no more output must not keep netui alive. Raw mode can
    // still be turned off then, as that writes nothing to it.
    thread::spawn(move || {
        thread::sleep(RESTORE_TIMEOUT);
        let _ = disable_raw_mode();
        let _ = emulate_default_handler(signal);
    });

    // Held until the process ends, so that nothing is drawn after the restore.
    let _stdout = io::stdout().lock();
    let _ = restore();
    let _ = emulate_default_handler(signal);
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
