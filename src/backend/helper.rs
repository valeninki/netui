//! Asks `netui-helper`, which is root, to put a profile into use.
//!
//! The helper undoes a profile that is not kept: if netui says so, if its bus connection goes,
//! or after three minutes. So every [`Trial`] has a connection of its own, and whatever ends
//! netui also ends the trial.

use std::time::Duration;

use netui_helper::{DnsOverTlsMode, Link, Profile, bus_error, service::STOPPING};
use tokio::sync::mpsc;
use zbus::{Connection, proxy};

use crate::app::BackendEvent;

use super::{
    ACCESS_DENIED, AUTHORIZATION_REQUIRED, BackendError, NO_REPLY,
    bus::{Bus, Cancel, within},
    call_error, is_service_unavailable_error, no_polkit_agent,
};

const HELPER: &str = "netui-helper";

/// How many helpers to ask if each one is just stopping.
const ATTEMPTS: u32 = 3;

/// See `netui_helper::service`. The bus starts the helper if it is not running.
#[proxy(
    interface = "dev.valentinus.netui1",
    default_service = "dev.valentinus.netui1",
    default_path = "/dev/valentinus/netui1"
)]
trait Helper {
    #[expect(clippy::too_many_arguments)]
    #[zbus(allow_interactive_auth)]
    fn apply(
        &self,
        interface: &str,
        ssid: &[u8],
        address: &[u8],
        gateway: &[u8],
        prefix: u8,
        dns_servers: Vec<Vec<u8>>,
        dns_over_tls: u8,
    ) -> zbus::Result<()>;
    fn keep(&self) -> zbus::Result<()>;
    fn revert(&self) -> zbus::Result<()>;
}

/// A profile that is in use until it is undone, unless it is kept.
pub struct Trial {
    connection: Connection,
    helper: HelperProxy<'static>,
    call_timeout: Duration,
}

/// Why there is no [`Trial`].
#[derive(Debug)]
pub struct NotApplied {
    pub reason: BackendError,
    /// If this is an error, the profile may still be in use, or be applied later.
    pub undone: Result<(), BackendError>,
    /// The helper was allowed to apply the profile and has failed. It undoes it then, but if that
    /// fails too, only the text of `reason` says so.
    pub has_helper_failed: bool,
}

impl Trial {
    /// Puts `profile` into use for `link`. Can mean that a person types a password.
    ///
    /// A helper that is stopping has done nothing for the call, so the next one is asked, but
    /// not forever. Each time is logged to `events`.
    pub async fn start(
        bus: &Bus,
        link: &Link,
        profile: &Profile,
        events: &mpsc::Sender<BackendEvent>,
        cancel: &mut Cancel,
    ) -> Result<Self, NotApplied> {
        let trial = Self::open(bus).await.map_err(|reason| NotApplied {
            reason,
            undone: Ok(()),
            has_helper_failed: false,
        })?;
        // Longer than the helper waits for polkit, networkd and resolved, so that it can still
        // say what went wrong. This is for all attempts together.
        let limit = bus.timeouts.authorize + 3 * trial.call_timeout;
        let apply = within(HELPER, limit, trial.apply(link, profile, events));
        match cancel.before(apply).await {
            Ok(()) => Ok(trial),
            // The call goes on without netui, and polkit may still be asking.
            Err(reason) if reason.is_unconfirmed() || matches!(reason, BackendError::Canceled) => {
                let undone = trial.revert().await;
                Err(NotApplied {
                    reason,
                    undone,
                    has_helper_failed: false,
                })
            }
            Err(reason) => {
                trial.close().await;
                Err(NotApplied {
                    undone: Ok(()),
                    has_helper_failed: !matches!(
                        reason,
                        BackendError::HelperMissing
                            | BackendError::HelperStopping
                            | BackendError::NotAuthorized(_)
                            | BackendError::HelperRefused(_)
                    ),
                    reason,
                })
            }
        }
    }

    async fn open(bus: &Bus) -> Result<Self, BackendError> {
        let call_timeout = bus.timeouts.call;
        // `Revert` waits for networkd and resolved, each for as long as one call may take.
        let connection = bus.connect(3 * call_timeout).await?;
        let helper = HelperProxy::new(&connection).await.map_err(failure)?;
        Ok(Self {
            connection,
            helper,
            call_timeout,
        })
    }

    async fn apply(
        &self,
        link: &Link,
        profile: &Profile,
        events: &mpsc::Sender<BackendEvent>,
    ) -> Result<(), BackendError> {
        let mut attempt = 1;
        loop {
            match self.call_apply(link, profile).await.map_err(failure) {
                Err(BackendError::HelperStopping) if attempt < ATTEMPTS => attempt += 1,
                result => return result,
            }
            let message =
                format!("[Profile] {HELPER} was stopping, trying again ({attempt} of {ATTEMPTS})");
            let _ = events.send(BackendEvent::Log(message)).await;
        }
    }

    async fn call_apply(&self, link: &Link, profile: &Profile) -> zbus::Result<()> {
        let ssid = match link {
            Link::Wifi { ssid, .. } => ssid.as_str().as_bytes(),
            Link::Ethernet { .. } => &[],
        };
        let (address, gateway, prefix) = match profile.address {
            Some(address) => (
                address.address().octets().to_vec(),
                address.gateway().octets().to_vec(),
                address.prefix(),
            ),
            None => (Vec::new(), Vec::new(), 0),
        };
        let servers = profile.dns_servers.as_slice().iter();
        let mode = match profile.dns_over_tls {
            DnsOverTlsMode::Default => 0,
            DnsOverTlsMode::Off => 1,
            DnsOverTlsMode::Strict => 2,
        };
        self.helper
            .apply(
                link.interface().as_str(),
                ssid,
                &address,
                &gateway,
                prefix,
                servers.map(|server| server.octets().to_vec()).collect(),
                mode,
            )
            .await
    }

    /// The profile stays in use. Only `Ok` means that. After an error that
    /// [`BackendError::is_unconfirmed`], it may or may not.
    pub async fn keep(self) -> Result<(), BackendError> {
        let keep = async { self.helper.keep().await.map_err(failure) };
        let result = within(HELPER, self.call_timeout, keep).await;
        // If the helper has not kept it, it undoes it now.
        self.close().await;
        result
    }

    /// The previous settings are back. Only `Ok` means that they are.
    pub async fn revert(self) -> Result<(), BackendError> {
        let result = self.helper.revert().await.map_err(failure);
        self.close().await;
        result
    }

    async fn close(self) {
        let _ = self.connection.close().await;
    }
}

fn failure(error: zbus::Error) -> BackendError {
    if is_service_unavailable_error(&error) {
        return BackendError::HelperMissing;
    }
    let Some((name, text)) = bus_error::reply(&error) else {
        return call_error(HELPER, error);
    };
    match name.as_str() {
        STOPPING => BackendError::HelperStopping,
        // It has crashed, or was killed.
        NO_REPLY => BackendError::HelperVanished,
        AUTHORIZATION_REQUIRED => no_polkit_agent(),
        ACCESS_DENIED => BackendError::HelperRefused(text.unwrap_or(name.as_str()).into()),
        _ => BackendError::Helper(text.unwrap_or(name.as_str()).into()),
    }
}
