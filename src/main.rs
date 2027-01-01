mod actions;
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

use actions::Actions;
use app::App;
use backend::{bus::Bus, networkd, spawn_wifi_listener, stored};
use connect::start_undoing_leftovers;
use crossterm::event::{self as crossterm_event, Event};
use event::{BackendEvent, Effect};
use input::handle_terminal_event;
use ratatui::{Terminal, backend::Backend};
use rustix::process::{DumpableBehavior, set_dumpable_behavior};
use terminal::Input;
use tokio::{
    runtime::{self, Runtime},
    sync::mpsc,
    time::MissedTickBehavior,
};
use ui::render;

const BACKEND_EVENT_CHANNEL_CAPACITY: usize = 64;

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

/// netui without its terminal. Only this passes on what `app` wants done, and always at once, so that
/// nothing can come in between.
struct Netui {
    app: App,
    actions: Actions,
    events: mpsc::Receiver<BackendEvent>,
}

impl Netui {
    fn new(bus: Bus) -> Self {
        let (sender, events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
        Self {
            app: App::new(),
            actions: Actions::new(bus, sender),
            events,
        }
    }

    async fn recv_backend_event(&mut self) -> Option<BackendEvent> {
        self.events.recv().await
    }

    fn apply_backend_event(&mut self, event: BackendEvent) {
        let effect = self.app.apply_backend_event(event);
        self.run(effect);
    }

    fn handle_terminal_event(&mut self, event: Event) {
        let effect = handle_terminal_event(&mut self.app, event);
        self.run(effect);
    }

    fn run(&mut self, effect: Option<Effect>) {
        if let Some(ending) = effect.and_then(|effect| self.actions.run(effect)) {
            self.app.quit(ending);
        }
    }

    /// See [`start_undoing_leftovers`]. To be called before anything else can start an action.
    fn undo_leftovers(&mut self) {
        if start_undoing_leftovers(&mut self.actions) {
            let is_first = self.app.begin_action();
            debug_assert!(is_first);
        }
    }

    /// Starts the backends without waiting for them. Each has its own task, so that one that
    /// hangs does not hold up the other.
    fn start_backends(&self) {
        let (bus, events) = (&self.actions.bus, &self.actions.events);
        spawn_wifi_listener(bus.clone(), events.clone(), self.app.actions_ended());
        networkd::spawn_listener(bus.clone(), events.clone());
        stored::spawn(bus.clone(), events.clone());
    }
}

async fn run(bus: Bus, core_dumps_off: rustix::io::Result<()>) -> Result<(), Box<dyn Error>> {
    let mut netui = Netui::new(bus);
    if let Err(error) = core_dumps_off {
        netui.app.add_log(format!(
            "Error: core dumps not turned off, so a crash can write a passphrase to disk: {error}"
        ));
    }
    let (bus, unkept) = (netui.actions.bus.clone(), netui.actions.unkept.clone());
    let undo = move || unkept.undo_at_once(&bus);
    terminal::handle_panics_and_signals(undo.clone())?;
    let (_restore_guard, mut terminal) = terminal::enter()?;
    let input = Input::open()?;
    netui.undo_leftovers();
    netui.start_backends();
    let result = run_app(&mut terminal, &mut netui, || next_terminal_event(&input)).await;
    let restore_result = terminal::restore();

    let last_words = match &result {
        Ok(last_words) => last_words.clone(),
        // The terminal has failed, so nobody can answer any more. The question is still open in
        // `netui`, or else the action would undo the mode as well, and ask for a second password.
        Err(_) => undo(),
    };
    if let Some(text) = last_words {
        terminal::print_last_words(&text);
    }
    result?;
    restore_result?;
    Ok(())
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
    netui: &mut Netui,
    mut next_event: impl FnMut() -> io::Result<Option<Event>>,
) -> Result<Option<String>, Box<dyn Error>>
where
    // Each backend has its own. That of the tests cannot fail, so it is no `io::Error`.
    B::Error: 'static,
{
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut is_outdated = true;
    let mut shown_by_clock = netui.app.shown_by_clock(Instant::now());

    while !netui.app.should_quit() {
        tokio::select! {
            Some(event) = netui.recv_backend_event() => {
                netui.apply_backend_event(event);
                is_outdated = true;
            }
            _ = tick.tick() => {
                while let Some(event) = next_event()? {
                    netui.handle_terminal_event(event);
                    is_outdated = true;
                }
                // Asked before drawing. If the time changes something in between, the next tick
                // draws once more.
                let by_clock = netui.app.shown_by_clock(Instant::now());
                if is_outdated || by_clock != shown_by_clock {
                    terminal.draw(|frame| render(frame, &mut netui.app))?;
                    is_outdated = false;
                    shown_by_clock = by_clock;
                }
            }
        }
    }

    Ok(netui.app.take_last_words())
}
