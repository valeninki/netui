//! Sets the DNS-over-TLS mode of a link, and checks that systemd-resolved uses it.
//!
//! resolved takes the setting only for links that systemd-networkd does not manage. For the
//! others it answers `LinkBusy`, and networkd has to be asked instead, as `resolvectl` does.
//! networkd must not be asked first: it accepts the call for a link it does not manage, and
//! then nothing happens.
//!
//! The setting belongs to the link, not to the Wi-Fi network. It outlives the connection.
//!
//! The mode that resolved reports is not proof that queries are encrypted, for two reasons:
//!
//! - resolved remembers for each DNS server whether to use TLS. If the mode changes through
//!   networkd, it goes on using plain DNS for the servers it knows, for minutes or hours.
//!   `ResetServerFeatures` makes it forget that. If the mode is set through resolved, it does
//!   so by itself.
//! - The mode of a link covers only the DNS servers of that link, and lookups can go to others.
//!   With the domain `~.` elsewhere, as for a VPN, the ordinary ones all do. The DNS servers
//!   and the mode of the link are then without effect.
//!
//! See `src/resolve/resolved-dns-server.c` and `dns_scope_good_domain` in systemd.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use tokio::fs;
use zbus::{Connection, proxy, proxy::CacheProperties, zvariant::OwnedObjectPath};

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
const NO_SUCH_LINK: &str = "org.freedesktop.resolve1.NoSuchLink";
const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const AUTHORIZATION_REQUIRED: &str = "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired";

/// The mode of a link that uses plain DNS only.
const OFF: &str = "no";

/// The domain that every name is in. `~.` in the configuration.
const EVERY_NAME: &str = ".";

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
    /// Makes resolved try the best protocol again with every DNS server. Needs the polkit
    /// action `org.freedesktop.resolve1.reset-server-features`.
    #[zbus(no_autostart, allow_interactive_auth)]
    fn reset_server_features(&self) -> zbus::Result<()>;
    /// DNS servers for certain domains, from `dns-delegate.d`. New in systemd 258.
    #[zbus(no_autostart)]
    fn list_delegates(&self) -> zbus::Result<Vec<(String, OwnedObjectPath)>>;

    /// The DNS servers of `resolved.conf` and of every link, but not those of delegates.
    #[zbus(property, name = "DNS")]
    fn dns(&self) -> zbus::Result<Vec<(i32, i32, Vec<u8>)>>;
    /// The global mode. It covers the servers that do not belong to a link.
    #[zbus(property, name = "DNSOverTLS")]
    fn dns_over_tls(&self) -> zbus::Result<String>;
    /// Where `/etc/resolv.conf` leads.
    #[zbus(property)]
    fn resolv_conf_mode(&self) -> zbus::Result<String>;
    /// The search and routing domains of `resolved.conf`, with the index 0, and of every
    /// link, but not those of delegates.
    #[zbus(property)]
    fn domains(&self) -> zbus::Result<Vec<(i32, String, bool)>>;
}

#[proxy(
    interface = "org.freedesktop.resolve1.DnsDelegate",
    default_service = "org.freedesktop.resolve1"
)]
trait ResolvedDelegate {
    #[zbus(property)]
    fn domains(&self) -> zbus::Result<Vec<(String, bool)>>;
}

#[proxy(
    interface = "org.freedesktop.resolve1.Link",
    default_service = "org.freedesktop.resolve1"
)]
trait ResolvedLink {
    /// The mode in use: that of the link, or else the global one.
    #[zbus(property, name = "DNSOverTLS")]
    fn dns_over_tls(&self) -> zbus::Result<String>;
    #[zbus(property, name = "DNS")]
    fn dns(&self) -> zbus::Result<Vec<(i32, Vec<u8>)>>;
    /// Whether lookups that no other link claims go to this one.
    #[zbus(property)]
    fn default_route(&self) -> zbus::Result<bool>;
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
/// name.
///
/// `Ok` for [`DnsOverTlsMode::Strict`] means that every lookup resolved sends to a DNS server
/// is encrypted, and that ordinary ones go to this link. If the mode was accepted, but netui cannot tell that much, the error is
/// [`BackendError::is_unconfirmed`]. For `Off`, `Ok` means that resolved uses the mode, and for
/// a reset, that it was accepted: there is no telling which mode should be in use after that.
pub async fn set_dns_over_tls(
    bus: &Bus,
    changed: &ChangedAdapters,
    network: &WifiNetwork,
    mode: DnsOverTlsMode,
) -> Result<String, BackendError> {
    let adapter = &network.objects.adapter;
    let (link, interface) = DnsLink::of(bus, network).await?;

    let previous = link.mode_in_use().await?;

    // Before the call, because this task can be ended while polkit is still asking, and the
    // answer then still counts.
    let is_first_change = changed.adapters().insert(adapter.clone());
    let mut manager = match link.set(mode).await {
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
        if manager == LinkManager::Networkd && previous == OFF {
            let reprobed = link.reprobe_unless_still_off().await;
            reprobed.map_err(BackendError::into_unconfirmed)?;
        }
        return Ok(interface);
    }

    let mut in_use = link.settled_mode(mode, manager).await?;
    if in_use != mode.resolved_mode() && manager == LinkManager::Nobody {
        // networkd can take over a link only once it is connected, if its `.network` file
        // matches the SSID. It then discards what resolved was told.
        manager = link.set(mode).await?;
        in_use = link.settled_mode(mode, manager).await?;
    }
    if in_use != mode.resolved_mode() {
        return Err(BackendError::OtherDnsOverTlsMode { in_use });
    }

    if mode == DnsOverTlsMode::Strict {
        let encrypted = async {
            if manager == LinkManager::Networkd {
                link.reprobe_servers().await?;
            }
            link.require_encrypted_lookups(bus, &interface).await
        };
        encrypted.await.map_err(BackendError::into_unconfirmed)?;
    }
    Ok(interface)
}

/// Why no ordinary lookup goes to the DNS servers of the adapter that `network` belongs to,
/// so that they and its mode are without effect. `None` if some do. Also returns the
/// adapter's kernel name. Changes nothing.
pub async fn find_bypass(
    bus: &Bus,
    network: &WifiNetwork,
) -> Result<(String, Option<String>), BackendError> {
    let (link, interface) = DnsLink::of(bus, network).await?;
    // DHCP comes after joining, and can bring domains for this link. If it brings no DNS
    // server, what others claim still counts.
    link.wait_for_servers().await?;
    let lookups = within(RESOLVED, bus.timeouts.call, link.lookups(bus)).await?;
    Ok((interface, lookups.bypass()))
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

/// The links that exist now, with their index and name.
async fn existing_links(bus: &Bus) -> Result<Vec<(i32, String)>, BackendError> {
    let failed = |error: std::io::Error| {
        BackendError::UnconfirmedDnsOverTls(format!("cannot list the links: {error}"))
    };
    let mut entries = fs::read_dir(bus.links()).await.map_err(failed)?;
    let mut links = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(failed)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Not everything there is a link, and a link can vanish at any time.
        if let Ok(ifindex) = ifindex(bus, &name).await {
            links.push((ifindex, name));
        }
    }
    Ok(links)
}

/// Who manages a link, as far as resolved knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkManager {
    Networkd,
    Nobody,
}

/// DNS servers that resolved could ask.
struct Servers {
    whose: String,
    /// The DoT mode that covers them.
    mode: String,
    /// Whether they have the domain [`EVERY_NAME`].
    claims_every_name: bool,
}

/// Where resolved can send lookups.
struct Lookups {
    /// Those of the link that is being set as well.
    servers: Vec<Servers>,
    link_claims_every_name: bool,
}

impl Lookups {
    /// Why no ordinary lookup goes to the link, if that is so.
    ///
    /// resolved asks the servers whose domain matches a name best. Those without a matching
    /// one are only asked if there are no such servers.
    fn bypass(&self) -> Option<String> {
        if self.link_claims_every_name {
            return None;
        }
        let others: Vec<&str> = self
            .servers
            .iter()
            .filter(|servers| servers.claims_every_name)
            .map(|servers| servers.whose.as_str())
            .collect();
        (!others.is_empty())
            .then(|| format!("Domains=~. sends all lookups to {}", others.join(" and ")))
    }
}

struct DnsLink {
    connection: Connection,
    ifindex: i32,
    timeouts: Timeouts,
}

impl DnsLink {
    /// The link of the adapter that `network` belongs to, and its kernel name.
    async fn of(bus: &Bus, network: &WifiNetwork) -> Result<(Self, String), BackendError> {
        let interface = wifi_interface_name(bus, network).await?;
        let link = Self {
            ifindex: ifindex(bus, &interface).await?,
            connection: bus.connect(bus.timeouts.call).await?,
            timeouts: bus.timeouts,
        };
        Ok((link, interface))
    }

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
        let mode = self.own_link().await?.dns_over_tls().await;
        mode.map_err(unreadable)
    }

    /// Makes resolved try TLS again with the DNS servers it already knows. Only useful once it
    /// has the new mode.
    async fn reprobe_servers(&self) -> Result<(), BackendError> {
        let resolved = self.resolved().await?;
        let call = async {
            let answer = resolved.reset_server_features().await;
            answer.map_err(|error| refusal(RESOLVED, error))
        };
        within(RESOLVED, self.timeouts.authorize, call)
            .await
            .map_err(|error| {
                BackendError::UnconfirmedDnsOverTls(format!(
                    "queries may stay unencrypted, {error}"
                ))
            })
    }

    /// Goes with a reset of a link that was off. The mode it goes back to can want TLS, and
    /// resolved would not use it with the DNS servers it knows.
    async fn reprobe_unless_still_off(&self) -> Result<(), BackendError> {
        let global_mode = self.resolved().await?.dns_over_tls().await;
        // If that is off too, the link most likely stays off.
        let patience = if global_mode.map_err(unreadable)? == OFF {
            self.timeouts.settle
        } else {
            self.timeouts.call
        };
        let started = Instant::now();
        while self.mode_in_use().await? == OFF {
            if started.elapsed() >= patience {
                return Ok(());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }

        // After disconnecting there are none left. resolved starts afresh with new ones.
        let servers = self.own_link().await?.dns().await;
        if servers.map_err(unreadable)?.is_empty() {
            return Ok(());
        }
        self.reprobe_servers().await
    }

    /// Fails unless ordinary lookups go to this link, and every DNS server that resolved
    /// could ask is asked over TLS only.
    ///
    /// Which one it asks depends on the name, and it can be several at once. So a server with a
    /// weaker mode counts, even if it is only used for some names.
    async fn require_encrypted_lookups(
        &self,
        bus: &Bus,
        interface: &str,
    ) -> Result<(), BackendError> {
        self.wait_until_used(interface).await?;
        within(RESOLVED, self.timeouts.call, self.find_weaker_servers(bus)).await
    }

    /// Waits until ordinary lookups go to this link. Right after joining a network, it has no
    /// address and no DNS servers yet.
    async fn wait_until_used(&self, interface: &str) -> Result<(), BackendError> {
        let started = Instant::now();
        loop {
            let link = self.own_link().await?;
            let has_servers = !link.dns().await.map_err(unreadable)?.is_empty();
            if has_servers && link.default_route().await.map_err(unreadable)? {
                return Ok(());
            }
            if started.elapsed() >= self.timeouts.call {
                return Err(BackendError::UnconfirmedDnsOverTls(if has_servers {
                    format!("ordinary lookups do not go to {interface}")
                } else {
                    format!("{interface} has no DNS servers yet")
                }));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn find_weaker_servers(&self, bus: &Bus) -> Result<(), BackendError> {
        let resolved = self.resolved().await?;
        let mode = resolved.resolv_conf_mode().await.map_err(unreadable)?;
        if !["stub", "static", "missing"].contains(&mode.as_str()) {
            return Err(BackendError::UnconfirmedDnsOverTls(format!(
                "programs may bypass {RESOLVED}, because /etc/resolv.conf is not its own"
            )));
        }

        let lookups = self.lookups(bus).await?;
        if let Some(reason) = lookups.bypass() {
            return Err(BackendError::UnconfirmedDnsOverTls(reason));
        }
        for Servers { whose, mode, .. } in lookups.servers {
            if mode != DnsOverTlsMode::Strict.resolved_mode() {
                return Err(BackendError::UnconfirmedDnsOverTls(format!(
                    "lookups can use {whose}, with the mode {mode:?}"
                )));
            }
        }
        Ok(())
    }

    async fn lookups(&self, bus: &Bus) -> Result<Lookups, BackendError> {
        let resolved = self.resolved().await?;
        let domains = resolved.domains().await.map_err(unreadable)?;
        let claims_every_name = |ifindex: i32| {
            domains
                .iter()
                .any(|(owner, domain, _)| *owner == ifindex && domain == EVERY_NAME)
        };

        let mut servers = Vec::new();
        let mut on_links = 0;
        for (ifindex, name) in existing_links(bus).await? {
            // resolved does not know a link that is just appearing or vanishing.
            let Some(link) = self.link(ifindex).await? else {
                continue;
            };
            let count = link.dns().await.map_err(unreadable)?.len();
            if count > 0 {
                servers.push(Servers {
                    whose: format!("the DNS servers of {name}"),
                    mode: link.dns_over_tls().await.map_err(unreadable)?,
                    claims_every_name: claims_every_name(ifindex),
                });
            }
            on_links += count;
        }

        // The index in this list does not tell global servers apart, because those with a
        // link-local or loopback address have one too.
        let is_any_global = resolved.dns().await.map_err(unreadable)?.len() != on_links;
        let delegates = self.delegates(&resolved).await?;
        if is_any_global || !delegates.is_empty() {
            let mode = resolved.dns_over_tls().await.map_err(unreadable)?;
            if is_any_global {
                servers.push(Servers {
                    whose: "global DNS servers".into(),
                    mode: mode.clone(),
                    claims_every_name: claims_every_name(0),
                });
            }
            for path in delegates {
                let delegate = ResolvedDelegateProxy::builder(&self.connection)
                    .path(path)
                    .map_err(unreadable)?
                    .cache_properties(CacheProperties::No)
                    .build()
                    .await
                    .map_err(unreadable)?;
                let domains = delegate.domains().await.map_err(unreadable)?;
                servers.push(Servers {
                    whose: "delegated DNS servers".into(),
                    mode: mode.clone(),
                    claims_every_name: domains.iter().any(|(domain, _)| domain == EVERY_NAME),
                });
            }
        }
        Ok(Lookups {
            servers,
            link_claims_every_name: claims_every_name(self.ifindex),
        })
    }

    async fn delegates(
        &self,
        resolved: &ResolvedManagerProxy<'_>,
    ) -> Result<Vec<OwnedObjectPath>, BackendError> {
        match resolved.list_delegates().await {
            Ok(delegates) => Ok(delegates.into_iter().map(|(_, path)| path).collect()),
            Err(zbus::Error::MethodError(name, ..)) if name.as_str() == UNKNOWN_METHOD => {
                Ok(Vec::new())
            }
            Err(error) => Err(unreadable(error)),
        }
    }

    /// Waits for the link to have a DNS server, but not forever.
    async fn wait_for_servers(&self) -> Result<(), BackendError> {
        let started = Instant::now();
        loop {
            let servers = self.own_link().await?.dns().await;
            if !servers.map_err(unreadable)?.is_empty() || started.elapsed() >= self.timeouts.call {
                return Ok(());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    // Neither proxy caches properties: not all changes are announced, and reading the cache has
    // no time limit.

    async fn own_link(&self) -> Result<ResolvedLinkProxy<'_>, BackendError> {
        self.link(self.ifindex)
            .await?
            .ok_or_else(|| BackendError::Unavailable(format!("{RESOLVED} does not know the link")))
    }

    /// `None` if resolved does not know the link.
    async fn link(&self, ifindex: i32) -> Result<Option<ResolvedLinkProxy<'_>>, BackendError> {
        let resolved = self.resolved().await?;
        let path = within(RESOLVED, self.timeouts.call, async {
            match resolved.get_link(ifindex).await {
                Ok(path) => Ok(Some(path)),
                Err(zbus::Error::MethodError(name, ..)) if name.as_str() == NO_SUCH_LINK => {
                    Ok(None)
                }
                Err(error) => Err(unreadable(error)),
            }
        });
        let Some(path) = path.await? else {
            return Ok(None);
        };
        let link = ResolvedLinkProxy::builder(&self.connection)
            .path(path)
            .map_err(unreadable)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(unreadable)?;
        Ok(Some(link))
    }

    async fn resolved(&self) -> Result<ResolvedManagerProxy<'_>, BackendError> {
        ResolvedManagerProxy::builder(&self.connection)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(unreadable)
    }
}

fn unreadable(error: zbus::Error) -> BackendError {
    dbus_service_error(RESOLVED, error)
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
