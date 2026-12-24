//! Sets the DNS-over-TLS mode of a link, and checks that systemd-resolved uses it.
//!
//! resolved takes the setting only for links that systemd-networkd does not manage. For the
//! others it answers `LinkBusy`, and networkd has to be asked instead, as `resolvectl` does.
//! networkd must not be asked first: it accepts the call for a link it does not manage, and
//! then nothing happens.
//!
//! The setting belongs to the link, not to the Wi-Fi network. It outlives the connection.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use tokio::fs;
use zbus::{
    Connection, proxy,
    proxy::CacheProperties,
    zvariant::{OwnedObjectPath, OwnedValue},
};

use super::{
    BackendError, DnsOverTlsMode, WifiNetwork,
    bus::{Bus, Timeouts, within},
    dbus_service_error,
    networkd::Network1ManagerProxy,
    wifi_interface_name,
};

const RESOLVED: &str = "systemd-resolved";
const NETWORKD: &str = "systemd-networkd";
const LINK_BUSY: &str = "org.freedesktop.resolve1.LinkBusy";
const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const AUTHORIZATION_REQUIRED: &str = "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired";

/// How often to look whether resolved has taken over the mode from networkd.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[proxy(
    interface = "org.freedesktop.resolve1.Manager",
    default_service = "org.freedesktop.resolve1",
    default_path = "/org/freedesktop/resolve1"
)]
trait ResolvedManager {
    /// Needs the polkit action `org.freedesktop.resolve1.set-dns-over-tls`.
    #[zbus(name = "SetLinkDNSOverTLS", no_autostart, allow_interactive_auth)]
    fn set_link_dns_over_tls(&self, ifindex: i32, mode: &str) -> zbus::Result<()>;
    #[zbus(no_autostart)]
    fn get_link(&self, ifindex: i32) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.freedesktop.resolve1.Link",
    default_service = "org.freedesktop.resolve1"
)]
trait ResolvedLink {
    /// The mode in use: that of the link, or else the global one.
    #[zbus(property, name = "DNSOverTLS")]
    fn dns_over_tls(&self) -> zbus::Result<OwnedValue>;
}

/// The adapters whose mode netui has changed and not reset since.
#[derive(Debug, Clone, Default)]
pub struct ChangedAdapters(Arc<Mutex<HashSet<OwnedObjectPath>>>);

impl ChangedAdapters {
    /// What to set on `adapter` for a network with the mode `chosen`. `None` leaves the
    /// adapter alone. Without a chosen mode, only what netui itself has set is reset, or the
    /// mode of the previous network would go on applying to this one.
    pub fn mode_to_set(
        &self,
        adapter: &OwnedObjectPath,
        chosen: DnsOverTlsMode,
    ) -> Option<DnsOverTlsMode> {
        let is_needed = chosen != DnsOverTlsMode::Default || self.adapters().contains(adapter);
        is_needed.then_some(chosen)
    }

    fn adapters(&self) -> MutexGuard<'_, HashSet<OwnedObjectPath>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Sets `mode` on the adapter that `network` belongs to, and returns the adapter's kernel
/// name. `Ok` means that resolved uses the mode, or for a reset, that it was accepted: there
/// is no telling which mode should be in use after that.
pub async fn set_dns_over_tls(
    bus: &Bus,
    changed: &ChangedAdapters,
    network: &WifiNetwork,
    mode: DnsOverTlsMode,
) -> Result<String, BackendError> {
    let adapter = &network.objects.adapter;
    let interface = wifi_interface_name(bus, network).await?;
    let link = DnsLink {
        ifindex: ifindex(bus, &interface).await?,
        connection: bus.connect(bus.timeouts.call).await?,
        timeouts: bus.timeouts,
    };

    // Before the call, because this task can be ended while polkit is still asking, and the
    // answer then still counts.
    let is_first_change = changed.adapters().insert(adapter.clone());
    let manager = match link.set(mode).await {
        Ok(manager) => manager,
        Err(error) => {
            if is_first_change && !error.is_timeout() {
                changed.adapters().remove(adapter);
            }
            return Err(error);
        }
    };
    if mode == DnsOverTlsMode::Default {
        changed.adapters().remove(adapter);
        return Ok(interface);
    }

    let mut in_use = link.settled_mode(mode, manager).await?;
    if in_use != mode.resolved_mode() && manager == LinkManager::Nobody {
        // networkd can take over a link only once it is connected, if its `.network` file
        // matches the SSID. It then discards what resolved was told.
        let manager = link.set(mode).await?;
        in_use = link.settled_mode(mode, manager).await?;
    }
    if in_use == mode.resolved_mode() {
        Ok(interface)
    } else {
        Err(BackendError::OtherDnsOverTlsMode { in_use })
    }
}

async fn ifindex(bus: &Bus, interface: &str) -> Result<i32, BackendError> {
    let failed = |error: &dyn std::fmt::Display| {
        BackendError::Operation(format!("no interface index for {interface}: {error}"))
    };
    fs::read_to_string(bus.links().join(interface).join("ifindex"))
        .await
        .map_err(|error| failed(&error))?
        .trim()
        .parse()
        .map_err(|error| failed(&error))
}

/// Who manages a link, as far as resolved knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkManager {
    Networkd,
    Nobody,
}

struct DnsLink {
    connection: Connection,
    ifindex: i32,
    timeouts: Timeouts,
}

impl DnsLink {
    async fn set(&self, mode: DnsOverTlsMode) -> Result<LinkManager, BackendError> {
        let mode = mode.resolved_mode();
        let resolved = self.resolved().await?;
        let call = async {
            match resolved.set_link_dns_over_tls(self.ifindex, mode).await {
                Ok(()) => Ok(true),
                // resolved checks this before it asks for authorization.
                Err(zbus::Error::MethodError(name, ..)) if name.as_str() == LINK_BUSY => Ok(false),
                Err(error) => Err(refusal(RESOLVED, error)),
            }
        };
        if within(RESOLVED, self.timeouts.authorize, call).await? {
            return Ok(LinkManager::Nobody);
        }

        let networkd = Network1ManagerProxy::new(&self.connection)
            .await
            .map_err(|error| refusal(NETWORKD, error))?;
        let call = async {
            let answer = networkd.set_link_dns_over_tls(self.ifindex, mode).await;
            answer.map_err(|error| refusal(NETWORKD, error))
        };
        within(NETWORKD, self.timeouts.authorize, call).await?;
        Ok(LinkManager::Networkd)
    }

    /// The mode in use once `wanted` has lasted for a moment, or any other mode that is still
    /// in use when it should have changed. networkd passes the mode on through a file, which
    /// resolved reads some time after networkd has answered.
    async fn settled_mode(
        &self,
        wanted: DnsOverTlsMode,
        manager: LinkManager,
    ) -> Result<String, BackendError> {
        let patience = match manager {
            LinkManager::Networkd => self.timeouts.call,
            LinkManager::Nobody => Duration::ZERO,
        };
        let started = Instant::now();
        let mut in_use_since = None;
        loop {
            let mode = within(RESOLVED, self.timeouts.call, self.mode_in_use()).await?;
            if mode == wanted.resolved_mode() {
                let since: &mut Instant = in_use_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= self.timeouts.settle {
                    return Ok(mode);
                }
            } else {
                in_use_since = None;
                if started.elapsed() >= patience {
                    return Ok(mode);
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn mode_in_use(&self) -> Result<String, BackendError> {
        let failed = |error| dbus_service_error(RESOLVED, error);
        let path = self.resolved().await?.get_link(self.ifindex).await;
        let link = ResolvedLinkProxy::builder(&self.connection)
            .path(path.map_err(failed)?)
            .map_err(failed)?
            // Changes are not announced, and reading the cache has no time limit.
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(failed)?;
        let mode = link.dns_over_tls().await.map_err(failed)?;
        String::try_from(mode).map_err(|error| failed(error.into()))
    }

    async fn resolved(&self) -> Result<ResolvedManagerProxy<'_>, BackendError> {
        ResolvedManagerProxy::new(&self.connection)
            .await
            .map_err(|error| dbus_service_error(RESOLVED, error))
    }
}

fn refusal(service: &'static str, error: zbus::Error) -> BackendError {
    if let zbus::Error::MethodError(name, ..) = &error {
        match name.as_str() {
            // systemd answers the same in both cases.
            ACCESS_DENIED => {
                return BackendError::NotAuthorized("authorization denied or polkit not running");
            }
            // netui allows polkit to ask, so this means that nobody is there to do it.
            AUTHORIZATION_REQUIRED => {
                return BackendError::NotAuthorized(
                    "authorization needed, but no polkit agent is running",
                );
            }
            _ => {}
        }
    }
    dbus_service_error(service, error)
}
