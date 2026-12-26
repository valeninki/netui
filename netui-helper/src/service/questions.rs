//! Which callers are waiting for polkit at the moment.
//!
//! A question can wait for a person for minutes, and anyone on the bus can cause one. So there
//! is a limit for each connection, for each user, who can have many connections, and for all
//! users together.

use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::oneshot;
use zbus::names::{OwnedUniqueName, UniqueName};

use super::Error;

const MAX_PER_USER: usize = 4;
/// Far less than the 128 unanswered calls that `dbus-daemon` allows a connection by default.
const MAX_TOTAL: usize = 32;
// One user must not be able to keep all others out.
const _: () = assert!(MAX_PER_USER < MAX_TOTAL);

#[derive(Default)]
pub struct Questions {
    open: Mutex<Vec<Entry>>,
}

/// There is at most one for each connection.
struct Entry {
    caller: OwnedUniqueName,
    /// `None` until it is known. It is not counted for the other limits until then.
    user: Option<u32>,
    /// `None` if the question cannot be canceled, or already is.
    cancel: Option<oneshot::Sender<Ended>>,
}

/// Dropped when a canceled question is over.
type Ended = oneshot::Sender<()>;

impl Questions {
    /// Fails if `caller` already has a question open.
    ///
    /// This does not wait for anything, so whatever the caller sends next finds the question.
    pub fn open(
        &self,
        caller: &UniqueName<'_>,
        can_be_canceled: bool,
    ) -> Result<Question<'_>, Error> {
        let mut open = self.lock();
        if open.iter().any(|entry| entry.caller == *caller) {
            return Err(Error::TooManyQuestions);
        }
        let (cancel, canceled) = oneshot::channel();
        open.push(Entry {
            caller: caller.to_owned().into(),
            user: None,
            cancel: can_be_canceled.then_some(cancel),
        });
        Ok(Question {
            questions: self,
            caller: caller.to_owned().into(),
            canceled,
        })
    }

    /// Cancels the question of `caller`, and waits until it is over. Returns false if there is
    /// none that can be canceled.
    pub async fn cancel(&self, caller: &UniqueName<'_>) -> bool {
        let cancel = self
            .lock()
            .iter_mut()
            .find(|entry| entry.caller == *caller)
            .and_then(|entry| entry.cancel.take());
        let Some(cancel) = cancel else {
            return false;
        };
        let (ended, end) = oneshot::channel();
        if cancel.send(ended).is_err() {
            return false;
        }
        // It is dropped without a value.
        let _ = end.await;
        true
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        // No change to the list can be left half done.
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Counts until it is dropped.
pub struct Question<'a> {
    questions: &'a Questions,
    caller: OwnedUniqueName,
    /// Is ready once the question is canceled, and fails if it cannot be.
    pub canceled: oneshot::Receiver<Ended>,
}

impl Question<'_> {
    /// Fails if `user`, or all users together, have too many questions open.
    pub fn count_for(&self, user: u32) -> Result<(), Error> {
        let mut open = self.questions.lock();
        let total = open.iter().filter(|entry| entry.user.is_some()).count();
        let of_user = open.iter().filter(|entry| entry.user == Some(user)).count();
        if of_user >= MAX_PER_USER || total >= MAX_TOTAL {
            return Err(Error::TooManyQuestions);
        }
        for entry in open.iter_mut().filter(|entry| entry.caller == self.caller) {
            entry.user = Some(user);
        }
        Ok(())
    }
}

impl Drop for Question<'_> {
    fn drop(&mut self) {
        let mut open = self.questions.lock();
        open.retain(|entry| entry.caller != self.caller);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens a question on a connection of its own.
    fn ask(questions: &Questions, connection: usize, user: u32) -> Result<Question<'_>, Error> {
        let caller = UniqueName::try_from(format!(":1.{connection}")).unwrap();
        let question = questions.open(&caller, true)?;
        question.count_for(user)?;
        Ok(question)
    }

    #[test]
    fn a_user_cannot_keep_others_out_with_many_connections() {
        let questions = Questions::default();
        let mut open: Vec<_> = (0..1000)
            .filter_map(|connection| ask(&questions, connection, 1000).ok())
            .collect();
        assert_eq!(open.len(), MAX_PER_USER);

        open.push(ask(&questions, 2000, 1001).unwrap());
        // One that is over makes room for the next, and a refused one does not count.
        open.remove(0);
        open.push(ask(&questions, 2001, 1000).unwrap());
        assert!(ask(&questions, 2002, 1000).is_err());
        drop(open);
        assert!(questions.lock().is_empty());
    }

    #[test]
    fn a_connection_has_one_question() {
        let questions = Questions::default();
        let question = ask(&questions, 1, 1000).unwrap();
        assert!(ask(&questions, 1, 1000).is_err());
        // The refused one has not taken the place of the first.
        assert!(ask(&questions, 1, 1000).is_err());
        drop(question);
        assert!(ask(&questions, 1, 1000).is_ok());
    }

    #[test]
    fn there_is_a_limit_for_all_users_together() {
        let questions = Questions::default();
        let open: Vec<_> = (0..1000)
            .filter_map(|user| ask(&questions, user as usize, user).ok())
            .collect();
        assert_eq!(open.len(), MAX_TOTAL);
    }
}
