//! Asks `netui-helper`, which is root, to put a profile into use or to remove it.
//!
//! The helper undoes a profile that is not kept: if netui says so, if its bus connection goes,
//! or after three minutes. So every [`Trial`] has a connection of its own, and whatever ends
//! netui also ends the trial.

use std::time::Duration;

use netui_helper::{DnsOverTlsMode, Link, Profile, bus_error, service::STOPPING};
use tokio::sync::mpsc;
use zbus::{Connection, proxy};

use crate::event::BackendEvent;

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
    #[zbus(allow_interactive_auth)]
    fn remove(&self, interface: &str, ssid: &[u8]) -> zbus::Result<()>;
    fn keep(&self) -> zbus::Result<()>;
    fn revert(&self) -> zbus::Result<()>;
}

/// A connection of its own to the helper.
pub struct Client {
    connection: Connection,
    helper: HelperProxy<'static>,
    call_timeout: Duration,
}

/// A profile that is in use until it is undone, unless it is kept.
pub struct Trial(Client);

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
        let client = Client::open(bus).await.map_err(|reason| NotApplied {
            reason,
            undone: Ok(()),
            has_helper_failed: false,
        })?;
        match client.apply(bus, link, profile, events, cancel).await {
            Ok(()) => Ok(Self(client)),
            // The call goes on without netui, and polkit may still be asking.
            Err(reason) if reason.is_unconfirmed() || matches!(reason, BackendError::Canceled) => {
                let undone = Self(client).revert().await;
                Err(NotApplied {
                    reason,
                    undone,
                    has_helper_failed: false,
                })
            }
            Err(reason) => {
                client.close().await;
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

    /// The profile stays in use. Only `Ok` means that. After an error that
    /// [`BackendError::is_unconfirmed`], it may or may not.
    ///
    /// Returns the connection, on which the profile can be removed. polkit then knows the caller
    /// already.
    pub async fn keep(self) -> Result<Client, BackendError> {
        let Self(client) = self;
        let keep = async { client.helper.keep().await.map_err(failure) };
        match within(HELPER, client.call_timeout, keep).await {
            Ok(()) => Ok(client),
            Err(error) => {
                // If the helper has not kept it, it undoes it now.
                client.close().await;
                Err(error)
            }
        }
    }

    /// The previous settings are back. Only `Ok` means that they are.
    pub async fn revert(self) -> Result<(), BackendError> {
        let Self(client) = self;
        let result = client.helper.revert().await.map_err(failure);
        client.close().await;
        result
    }
}

impl Client {
    pub async fn open(bus: &Bus) -> Result<Self, BackendError> {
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
        bus: &Bus,
        link: &Link,
        profile: &Profile,
        events: &mpsc::Sender<BackendEvent>,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        let call = move || self.call_apply(link, profile);
        self.authorized(bus, call, events, cancel).await
    }

    /// Takes the profile of `link` out of use for good. Can mean that a person types a password.
    ///
    /// Nothing can take this back. If the user cancels, closing the connection only ends the
    /// question for a password. So after that, as after an error that
    /// [`BackendError::is_unconfirmed`], the profile may be gone or not.
    pub async fn remove(
        self,
        bus: &Bus,
        link: &Link,
        events: &mpsc::Sender<BackendEvent>,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        let interface = link.interface().as_str();
        let call = || self.helper.remove(interface, ssid(link));
        let result = self.authorized(bus, call, events, cancel).await;
        self.close().await;
        result
    }

    /// Makes a call that polkit has to allow first, again if the helper is stopping.
    async fn authorized<F: Future<Output = zbus::Result<()>>>(
        &self,
        bus: &Bus,
        call: impl Fn() -> F,
        events: &mpsc::Sender<BackendEvent>,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        let attempts = async {
            let mut attempt = 1;
            loop {
                match call().await.map_err(failure) {
                    Err(BackendError::HelperStopping) if attempt < ATTEMPTS => attempt += 1,
                    result => return result,
                }
                let message = format!(
                    "[Profile] {HELPER} was stopping, trying again ({attempt} of {ATTEMPTS})"
                );
                let _ = events.send(BackendEvent::Log(message)).await;
            }
        };
        // Longer than the helper waits for polkit, networkd and resolved, so that it can still
        // say what went wrong. This is for all attempts together.
        let limit = bus.timeouts.authorize + 3 * self.call_timeout;
        cancel.before(within(HELPER, limit, attempts)).await
    }

    async fn call_apply(&self, link: &Link, profile: &Profile) -> zbus::Result<()> {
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
                ssid(link),
                &address,
                &gateway,
                prefix,
                servers.map(|server| server.octets().to_vec()).collect(),
                mode,
            )
            .await
    }

    pub async fn close(self) {
        let _ = self.connection.close().await;
    }
}

/// As the helper takes it: empty on Ethernet.
fn ssid(link: &Link) -> &[u8] {
    match link {
        Link::Wifi { ssid, .. } => ssid.as_str().as_bytes(),
        Link::Ethernet { .. } => &[],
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
