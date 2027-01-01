//! What the footer says, and the log.

use std::{
    collections::{HashMap, VecDeque},
    time::Instant,
};

use crate::{event::Source, text::sanitize};

/// The oldest entries are dropped beyond this.
const LOG_CAPACITY: usize = 200;

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::Wifi => "Wi-Fi",
            Self::WifiScan => "Wi-Fi scan",
            Self::Networkd => "networkd",
        }
    }
}

/// Something the footer can say.
#[derive(Debug)]
pub(super) struct Status {
    pub(super) text: String,
    pub(super) is_error: bool,
    /// Higher for what appeared later.
    order: u64,
    pub(super) since: Instant,
    /// The action that has ended with this success, so that its DoT reset can replace it.
    ended: Option<u64>,
}

#[derive(Debug, Default)]
pub(super) struct StatusLine {
    /// The result of the last action or key press.
    notice: Option<Status>,
    /// The error of each source that is failing.
    failures: HashMap<Source, Status>,
    /// Puts `notice` and `failures` in the order they appeared.
    order: u64,
    log: VecDeque<String>,
}

impl StatusLine {
    fn status(&mut self, text: String, is_error: bool) -> Status {
        self.order += 1;
        Status {
            text,
            is_error,
            order: self.order,
            since: Instant::now(),
            ended: None,
        }
    }

    pub(super) fn notify(&mut self, message: impl Into<String>) {
        self.notice = Some(self.status(message.into(), false));
    }

    pub(super) fn notify_error(&mut self, message: String) {
        self.notice = Some(self.status(message, true));
    }

    /// The success that the action numbered `action` has ended with.
    pub(super) fn notify_ended(&mut self, action: u64, message: String) {
        let mut notice = self.status(message, false);
        notice.ended = Some(action);
        self.notice = Some(notice);
    }

    /// Whether the last notice is the success that the action numbered `action` has ended with.
    pub(super) fn is_ended_by(&self, action: u64) -> bool {
        self.notice
            .as_ref()
            .is_some_and(|notice| notice.ended == Some(action))
    }

    /// Removes the last notice, unless it says why something failed.
    pub(super) fn drop_notice_unless_error(&mut self) {
        self.notice.take_if(|notice| !notice.is_error);
    }

    /// An error that only repeats is neither logged nor shown again, so that it does not
    /// keep replacing what has happened since.
    pub(super) fn fail(&mut self, source: Source, error: String) {
        let message = format!("Error: {error}");
        if self
            .failures
            .get(&source)
            .is_some_and(|failure| failure.text == message)
        {
            return;
        }

        self.add_log(format!("[{}] {message}", source.label()));
        let failure = self.status(message, true);
        self.failures.insert(source, failure);
    }

    pub(super) fn recover(&mut self, source: Source) {
        if self.failures.remove(&source).is_some() {
            self.add_log(format!("[{}] working again", source.label()));
        }
    }

    /// Stops showing the error of `source`, which does not work again.
    pub(super) fn drop_failure(&mut self, source: Source) {
        self.failures.remove(&source);
    }

    /// The newest of the last notice and the errors that still hold.
    pub(super) fn shown(&self) -> Option<&Status> {
        self.notice
            .iter()
            .chain(self.failures.values())
            .max_by_key(|status| status.order)
    }

    /// Logs exist only to be read, so they are stored sanitized.
    pub(super) fn add_log(&mut self, message: String) {
        self.log.push_back(sanitize(&message));
        if self.log.len() > LOG_CAPACITY {
            self.log.pop_front();
        }
    }

    /// Oldest first.
    pub(super) fn logs(&self) -> impl Iterator<Item = &str> {
        self.log.iter().map(String::as_str)
    }
}
