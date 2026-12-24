//! The connection to the system bus, how long to wait for an answer on it, and how to stop
//! waiting.

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::sync::watch;
use zbus::{Connection, connection::Builder};

use super::{BackendError, call_error};

pub const BUS: &str = "the system bus";

/// How long netui waits for an answer. zbus itself would wait forever.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// Connecting to the bus, and every call that is not named below.
    pub call: Duration,
    /// Joining a network. The access point, its login server and DHCP can all be slow.
    pub join: Duration,
    /// Calls that polkit has to allow first, as it may be asking a person.
    pub authorize: Duration,
    /// Getting a service to give up what the user canceled.
    pub cancel: Duration,
    /// How long a setting has to last before it counts as being in use.
    pub settle: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            call: Duration::from_secs(10),
            join: Duration::from_secs(90),
            authorize: Duration::from_secs(120),
            cancel: Duration::from_secs(5),
            settle: Duration::from_secs(1),
        }
    }
}

/// Where the system bus is, and the limits for using it.
#[derive(Debug, Clone, Default)]
pub struct Bus {
    /// `None` for the real system bus.
    address: Option<String>,
    /// `None` for the real links.
    links: Option<PathBuf>,
    pub timeouts: Timeouts,
}

impl Bus {
    #[cfg(test)]
    pub(crate) fn at(address: &str, links: PathBuf, timeouts: Timeouts) -> Self {
        Self {
            address: Some(address.into()),
            links: Some(links),
            timeouts,
        }
    }

    /// The directory with one entry per network link.
    pub fn links(&self) -> &Path {
        self.links.as_deref().unwrap_or(Path::new("/sys/class/net"))
    }

    /// Opens a connection of its own. A call on it fails after `call_timeout`.
    ///
    /// zbus applies that limit to method calls only. It does not cover the property cache
    /// of a proxy, so build every proxy that reads properties without one. It does not cover
    /// calls with flags such as `no_autostart` either, so put those in [`within`].
    pub async fn connect(&self, call_timeout: Duration) -> Result<Connection, BackendError> {
        let connect = async {
            match &self.address {
                Some(address) => Builder::address(address.as_str())?,
                None => Builder::system()?,
            }
            .method_timeout(call_timeout)
            .build()
            .await
        };
        within(BUS, self.timeouts.call, async {
            connect.await.map_err(|error| call_error(BUS, error))
        })
        .await
    }
}

/// Runs `work`, and drops it if `service` has not answered within `limit`.
pub async fn within<T>(
    service: &str,
    limit: Duration,
    work: impl Future<Output = Result<T, BackendError>>,
) -> Result<T, BackendError> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(BackendError::no_answer(service)))
}

/// Cancels the action that has the matching [`Cancel`].
#[derive(Debug)]
pub struct CancelHandle(watch::Sender<bool>);

impl CancelHandle {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_canceled(&self) -> bool {
        *self.0.borrow()
    }
}

/// Tells a running action that the user no longer wants it.
#[derive(Debug)]
pub struct Cancel(watch::Receiver<bool>);

impl Cancel {
    pub fn new() -> (CancelHandle, Self) {
        let (sender, receiver) = watch::channel(false);
        (CancelHandle(sender), Self(receiver))
    }

    #[cfg(test)]
    pub(crate) fn never() -> Self {
        Self::new().1
    }

    pub fn is_requested(&self) -> bool {
        *self.0.borrow()
    }

    /// Returns once the user cancels. Quitting is not canceling, so this never returns if
    /// the handle is dropped.
    pub async fn requested(&mut self) {
        let handle_dropped = self.0.wait_for(|canceled| *canceled).await.is_err();
        if handle_dropped {
            std::future::pending().await
        }
    }

    /// Runs `work`, and drops it if the user cancels first.
    pub async fn before<T>(
        &mut self,
        work: impl Future<Output = Result<T, BackendError>>,
    ) -> Result<T, BackendError> {
        tokio::select! {
            biased;
            // First, because work that is done can no longer be canceled.
            result = work => result,
            () = self.requested() => Err(BackendError::Canceled),
        }
    }
}
