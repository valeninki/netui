mod app;
mod apply;
mod backend;
#[cfg(test)]
mod behavior_tests;
mod connect;
mod event;
mod input;
mod model;
mod secret;
#[cfg(test)]
#[path = "../netui-helper/src/strategies.rs"]
#[allow(dead_code, reason = "the tests of the helper use the rest")]
mod strategies;
mod terminal;
mod text;
mod ui;

use std::{
    error::Error,
    io,
    time::{Duration, Instant},
};

use app::App;
use backend::{bus::Bus, networkd, spawn_wifi_listener, stored};
use connect::undo_leftovers;
use crossterm::event::{self as crossterm_event, Event};
use input::handle_terminal_event;
use ratatui::{Terminal, backend::Backend};
use rustix::process::{DumpableBehavior, set_dumpable_behavior};
use terminal::Input;
use tokio::{
    runtime::{self, Runtime},
    time::MissedTickBehavior,
};
use ui::render;

fn main() -> Result<(), Box<dyn Error>> {
    // A crash must not write a passphrase to disk. A size limit of 0 (`RLIMIT_CORE`) is not
    // enough: the kernel ignores it if core dumps go to a program, such as systemd-coredump.
    let core_dumps_off = set_dumpable_behavior(DumpableBehavior::NotDumpable);
    runtime()?.block_on(run(Bus::default(), core_dumps_off))
}

/// Two threads are enough: netui mostly waits. The default is one per core, and the allocator keeps
/// memory for each.
fn runtime() -> io::Result<Runtime> {
    runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

async fn run(bus: Bus, core_dumps_off: rustix::io::Result<()>) -> Result<(), Box<dyn Error>> {
    let mut app = App::new(bus);
    if let Err(error) = core_dumps_off {
        app.add_log(format!(
            "Error: core dumps not turned off, so a crash can write a passphrase to disk: {error}"
        ));
    }
    let (bus, unkept) = (app.bus(), app.unkept_modes());
    let undo = move || unkept.undo_at_once(&bus);
    terminal::handle_panics_and_signals(undo.clone())?;
    let (_restore_guard, mut terminal) = terminal::enter()?;
    let input = Input::open()?;
    undo_leftovers(&mut app);
    start_backends(&app);
    let result = run_app(&mut terminal, app, || next_terminal_event(&input)).await;
    let restore_result = terminal::restore();

    let last_words = match &result {
        Ok(last_words) => last_words.clone(),
        // The terminal has failed, so nobody can answer any more.
        Err(_) => undo(),
    };
    if let Some(text) = last_words {
        terminal::print_last_words(&text);
    }
    result?;
    restore_result?;
    Ok(())
}

/// Starts the backends without waiting for them. Each has its own task, so that one that
/// hangs does not hold up the other.
fn start_backends(app: &App) {
    spawn_wifi_listener(app.bus(), app.backend_event_sender(), app.actions_ended());
    networkd::spawn_listener(app.bus(), app.backend_event_sender());
    stored::spawn(app.bus(), app.backend_event_sender());
}

/// The next event that is already there, without waiting for one.
fn next_terminal_event(input: &Input) -> io::Result<Option<Event>> {
    input.end_if_gone()?;
    if crossterm_event::poll(Duration::ZERO)? {
        crossterm_event::read().map(Some)
    } else {
        Ok(None)
    }
}

/// Looks for keys all the time, but draws only if the screen may have changed: after an event or a
/// key, and when the time changes what is shown. Returns what the user has to know after netui has
/// ended.
async fn run_app<B: Backend>(
    terminal: &mut Terminal<B>,
    mut app: App,
    mut next_event: impl FnMut() -> io::Result<Option<Event>>,
) -> Result<Option<String>, Box<dyn Error>>
where
    // Each backend has its own. That of the tests cannot fail, so it is no `io::Error`.
    B::Error: 'static,
{
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut is_outdated = true;
    let mut shown_by_clock = app.shown_by_clock(Instant::now());

    while !app.should_quit() {
        tokio::select! {
            Some(event) = app.recv_backend_event() => {
                app.apply_backend_event(event);
                is_outdated = true;
            }
            _ = tick.tick() => {
                while let Some(event) = next_event()? {
                    handle_terminal_event(&mut app, event);
                    is_outdated = true;
                }
                // Asked before drawing. If the time changes something in between, the next tick
                // draws once more.
                let by_clock = app.shown_by_clock(Instant::now());
                if is_outdated || by_clock != shown_by_clock {
                    terminal.draw(|frame| render(frame, &mut app))?;
                    is_outdated = false;
                    shown_by_clock = by_clock;
                }
            }
        }
    }

    Ok(app.take_last_words())
}
