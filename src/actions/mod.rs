//! Does what [`crate::app::App`] has decided. Starts and ends every action.

mod apply;
mod connect;
mod forget;

use std::collections::HashMap;

use tokio::{sync::mpsc, task::AbortHandle};
use zbus::OwnedObjectPath;

use apply::{Status, start_applying};
pub use connect::start_undoing_leftovers;
use connect::{Reset, start_connection, start_disconnection};
use forget::start_forgetting;

use crate::{
    backend::{
        bus::{Bus, Cancel, CancelHandle},
        resolved::ChangedAdapters,
        stored,
        unkept::UnkeptModes,
    },
    event::{BackendEvent, Effect, Ending},
};

/// How an action ended.
pub struct Done {
    pub status: Status,
    /// Only a DoT reset. It runs after the status, and a new action on the adapter ends it.
    pub then: Option<Reset>,
}

impl From<Status> for Done {
    fn from(status: Status) -> Self {
        Self { status, then: None }
    }
}

pub struct Actions {
    pub bus: Bus,
    pub events: mpsc::Sender<BackendEvent>,
    pub changed: ChangedAdapters,
    pub unkept: UnkeptModes,
    /// Cancels the action that was started last, which may have ended.
    running: Option<CancelHandle>,
    /// How many actions were started. As only one runs at a time, that is also how many had ended
    /// when the next one begins, see [`crate::app::App::action_number`].
    started: u64,
    /// The last connection or disconnection on each adapter. After its action has ended,
    /// it may still be setting the DNS policy.
    adapter_tasks: HashMap<OwnedObjectPath, AbortHandle>,
}

impl Actions {
    pub fn new(bus: Bus, events: mpsc::Sender<BackendEvent>) -> Self {
        Self {
            bus,
            events,
            changed: ChangedAdapters::default(),
            unkept: UnkeptModes::default(),
            running: None,
            started: 0,
            adapter_tasks: HashMap::new(),
        }
    }

    /// Returns what comes of [`Effect::Quit`], and nothing for the others.
    #[must_use]
    pub fn run(&mut self, effect: Effect) -> Option<Ending> {
        match effect {
            Effect::Connect {
                network,
                wanted,
                password,
            } => start_connection(self, network, wanted, password),
            Effect::Disconnect { network } => start_disconnection(self, network),
            Effect::Forget { network } => start_forgetting(self, network),
            Effect::Apply(wanted) => start_applying(self, wanted),
            Effect::ReadProfiles => stored::spawn(self.bus.clone(), self.events.clone()),
            Effect::Cancel => self.cancel(),
            Effect::Quit { at_once } => return Some(self.quit(at_once)),
        }
        None
    }

    /// Starts the action that `work` does. To be called only if no other is running. This sends its
    /// only [`BackendEvent::ActionCompleted`], whatever `work` returns, and then runs the reset.
    ///
    /// With `adapter`, this ends what is left of the previous connection or disconnection there, so
    /// that its DNS policy cannot replace the one that `work` sets.
    pub fn start<F>(&mut self, adapter: Option<OwnedObjectPath>, work: impl FnOnce(Cancel) -> F)
    where
        F: Future<Output = Done> + Send + 'static,
    {
        let (handle, cancel) = Cancel::new();
        self.running = Some(handle);
        let action = self.started;
        self.started += 1;
        let has_stopped_reset = adapter.as_ref().is_some_and(|it| self.end_adapter_task(it));
        let events = self.events.clone();
        let work = work(cancel);

        let task = tokio::spawn(async move {
            if has_stopped_reset {
                let message = "[DNS] Stopped waiting for DoT because of a new action";
                let _ = events.send(BackendEvent::Log(message.into())).await;
            }
            let Done { status, then } = work.await;
            // Nothing may be on trial any more, because the next action can start now.
            let _ = events.send(BackendEvent::ActionCompleted(status)).await;
            if let Some(reset) = then {
                reset.run(action, &events).await;
            }
        });
        if let Some(adapter) = adapter {
            self.adapter_tasks.insert(adapter, task.abort_handle());
        }
    }

    /// Ends the last connection or disconnection on `adapter`. Returns whether it was still
    /// running. As its action has ended, what is left is the DNS policy.
    pub fn end_adapter_task(&mut self, adapter: &OwnedObjectPath) -> bool {
        let Some(previous) = self.adapter_tasks.remove(adapter) else {
            return false;
        };
        let is_running = !previous.is_finished();
        previous.abort();
        is_running
    }

    /// The last connection or disconnection on `adapter`, see [`Self::start`].
    pub fn adapter_task(&self, adapter: &OwnedObjectPath) -> Option<AbortHandle> {
        self.adapter_tasks.get(adapter).cloned()
    }

    /// The same for every other adapter.
    pub fn other_adapter_tasks(&self, adapter: &OwnedObjectPath) -> Vec<AbortHandle> {
        let tasks = self.adapter_tasks.iter();
        let others = tasks.filter(|(other, _)| *other != adapter);
        others.map(|(_, task)| task.clone()).collect()
    }

    /// Does nothing if the action has ended.
    fn cancel(&self) {
        if let Some(action) = &self.running {
            action.cancel();
        }
    }

    fn quit(&self, at_once: bool) -> Ending {
        if at_once {
            let last_words = self.unkept.left_behind();
            return Ending::Now { last_words };
        }
        if !self.unkept.close() {
            return Ending::Now { last_words: None };
        }
        self.cancel();
        Ending::OnceUndone
    }
}
