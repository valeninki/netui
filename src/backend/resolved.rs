//! What systemd-resolved does with the DNS servers and the DNS-over-TLS mode of a link.
//!
//! On a link that systemd-networkd manages, both belong into the link's profile, and netui only
//! checks here that they are in use. resolved takes a mode over D-Bus only for the other links.
//! Setting it through networkd instead, as `resolvectl` does, would work, but that outranks the
//! profile until it is reverted.
//!
//! A mode that is set here belongs to the link, not to the Wi-Fi network. It outlives the
//! connection.
//!
//! The mode that resolved reports is not proof that queries are encrypted, for two reasons:
//!
//! - resolved remembers for each DNS server whether to use TLS. If the mode changes through
//!   networkd, it goes on using plain DNS for the servers it knows, for minutes or hours.
//!   `ResetServerFeatures` makes it forget that. The helper calls it after a change, but cannot
//!   know what happens until the network of the profile is joined. See [`ServerMemory`]. If the
//!   mode is set through resolved, it forgets by itself.
//! - The mode of a link covers only the DNS servers of that link, and lookups can go to others.
//!   With the domain `~.` elsewhere, as for a VPN, the ordinary ones all do. The DNS servers
//!   and the mode of the link are then without effect.
//!
//! See `src/resolve/resolved-dns-server.c` and `dns_scope_good_domain` in systemd.

use std::{
    collections::HashSet,
    future::Future,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use netui_helper::Profile;
use tokio::fs;
use zbus::{Connection, proxy, proxy::CacheProperties, zvariant::OwnedObjectPath};

use super::{
    BackendError, DnsOverTlsMode, WifiNetwork,
    bus::{Bus, Timeouts, within},
    dbus_service_error,
};

pub(super) const RESOLVED: &str = "systemd-resolved";
const LINK_BUSY: &str = "org.freedesktop.resolve1.LinkBusy";
const NO_SUCH_LINK: &str = "org.freedesktop.resolve1.NoSuchLink";
const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const AUTHORIZATION_REQUIRED: &str = "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired";

/// The domain that every name is in. `~.` in the configuration.
const EVERY_NAME: &str = ".";

const AF_INET: i32 = 2;

/// How often to look whether something has changed.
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

/// The adapters whose mode netui has changed through resolved and not reset since.
#[derive(Debug, Clone, Default)]
pub struct ChangedAdapters(Arc<Mutex<HashSet<OwnedObjectPath>>>);

impl ChangedAdapters {
    pub fn contains(&self, adapter: &OwnedObjectPath) -> bool {
        self.adapters().contains(adapter)
    }

    pub fn insert(&self, adapter: &OwnedObjectPath) {
        self.adapters().insert(adapter.clone());
    }

    fn adapters(&self) -> MutexGuard<'_, HashSet<OwnedObjectPath>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The links that netui has last seen in the strict mode, with every lookup encrypted.
///
/// The mode alone does not say that, because resolved may have learned to use plain DNS before
/// the link had it.
#[derive(Debug, Clone, Default)]
pub struct EncryptedLinks(Arc<Mutex<HashSet<String>>>);

impl EncryptedLinks {
    pub fn insert(&self, interface: &str) {
        self.links().insert(interface.into());
    }

    /// Whether `interface` was one of them. It no longer is, because it is about to change.
    pub fn take(&self, interface: &str) -> bool {
        self.links().remove(interface)
    }

    fn links(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Sets `mode` on the adapter that `network` belongs to. Fails if networkd manages the link:
/// the mode then belongs into the profile.
///
/// `Ok` for [`DnsOverTlsMode::Strict`] means that every lookup resolved sends to a DNS server
/// is encrypted, and that ordinary ones go to this link. If the mode was accepted, but netui
/// cannot tell that much, the error is [`BackendError::is_unconfirmed`]. For `Off`, `Ok` means
/// that resolved uses the mode, and for a reset, that it was accepted: there is no telling which
/// mode should be in use after that.
pub async fn set_dns_over_tls(
    bus: &Bus,
    changed: &ChangedAdapters,
    network: &WifiNetwork,
    mode: DnsOverTlsMode,
) -> Result<(), BackendError> {
    let (adapter, interface) = (&network.objects.adapter, &network.objects.interface);
    let link = DnsLink::open(bus, interface).await?;

    // Before the call, because this task can be ended while polkit is still asking, and the
    // answer then still counts.
    let is_first_change = changed.adapters().insert(adapter.clone());
    match link.set(mode).await {
        Ok(()) => {}
        // networkd has taken over the link since, and resolved has dropped what it was told.
        Err(BackendError::ManagedByNetworkd) if mode == DnsOverTlsMode::Default => {}
        Err(error) => {
            if is_first_change && !error.is_timeout() {
                changed.adapters().remove(adapter);
            }
            return Err(error);
        }
    }
    if mode == DnsOverTlsMode::Default {
        changed.adapters().remove(adapter);
        return Ok(());
    }

    // It was accepted, so from here on it may be in use whatever goes wrong.
    let in_use = link.settled_mode(mode).await;
    let in_use = in_use.map_err(BackendError::into_unconfirmed)?;
    if in_use != mode.resolved_mode() {
        return Err(BackendError::OtherDnsOverTlsMode { in_use });
    }
    if mode == DnsOverTlsMode::Strict {
        // resolved starts over with the servers by itself.
        let memory = ServerMemory::Empty;
        let encrypted = link
            .require_encrypted_lookups(bus, interface, &memory)
            .await;
        encrypted.map_err(BackendError::into_unconfirmed)?;
    }
    Ok(())
}

/// Why no ordinary lookup goes to the DNS servers of `interface`, so that they and its mode are
/// without effect. `None` if some do. Changes nothing.
pub async fn find_bypass(bus: &Bus, interface: &str) -> Result<Option<String>, BackendError> {
    let link = DnsLink::open(bus, interface).await?;
    // DHCP comes after joining, and can bring domains for this link. If it brings no DNS
    // server, what others claim still counts.
    link.wait_for_servers().await?;
    let lookups = within(RESOLVED, bus.timeouts.call, link.lookups(bus)).await?;
    Ok(lookups.bypass())
}

/// The address family and the address of a DNS server.
type Server = (i32, Vec<u8>);

/// Which DNS servers of a link resolved may have learned to use without TLS.
///
/// resolved goes on with that for a server for as long as the link has it, also if the link
/// joins another network with the same server and a stricter mode in between.
pub enum ServerMemory {
    /// It has not, or was told to try again.
    Empty,
    Some {
        link: DnsLink,
        servers: Vec<Server>,
    },
    /// It could not be read.
    Unknown,
}

impl ServerMemory {
    /// As it is now, before `interface` joins another network. `was_encrypted` is what
    /// [`EncryptedLinks`] says about it.
    pub async fn read(bus: &Bus, interface: &str, was_encrypted: bool) -> Self {
        let read = async {
            let link = DnsLink::open(bus, interface).await?;
            // As long as it stays strict, resolved cannot learn to use plain DNS.
            let is_strict = link.mode_in_use().await? == DnsOverTlsMode::Strict.resolved_mode();
            let servers = if was_encrypted && is_strict {
                Vec::new()
            } else {
                link.servers().await?
            };
            Ok((link, servers))
        };
        match read.await {
            Ok((_, servers)) if servers.is_empty() => Self::Empty,
            Ok((link, servers)) => Self::Some { link, servers },
            Err(error) if BackendError::is_service_unavailable(&error) => Self::Empty,
            Err(_) => Self::Unknown,
        }
    }

    /// Does `work`, and notices if the link is without all of the servers meanwhile. resolved
    /// has then forgotten them.
    pub async fn watch_during<T>(&mut self, work: impl Future<Output = T>) -> T {
        let Self::Some { link, servers } = self else {
            return work.await;
        };
        let forgotten = async {
            loop {
                if let Ok(now) = link.servers().await
                    && !now.iter().any(|server| servers.contains(server))
                {
                    return;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        };
        let mut work = pin!(work);
        tokio::select! {
            result = &mut work => return result,
            () = forgotten => {}
        }
        *self = Self::Empty;
        work.await
    }

    fn may_have_one_of(&self, servers: &[Server]) -> bool {
        match self {
            Self::Empty => false,
            Self::Some { servers: known, .. } => {
                servers.iter().any(|server| known.contains(server))
            }
            Self::Unknown => true,
        }
    }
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
        if let Ok(ifindex) = bus.ifindex(&name).await {
            links.push((ifindex, name));
        }
    }
    Ok(links)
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

/// One link, as resolved knows it.
pub struct DnsLink {
    connection: Connection,
    ifindex: i32,
    timeouts: Timeouts,
}

impl DnsLink {
    pub async fn open(bus: &Bus, interface: &str) -> Result<Self, BackendError> {
        Ok(Self {
            ifindex: bus.ifindex(interface).await?,
            connection: bus.connect(bus.timeouts.call).await?,
            timeouts: bus.timeouts,
        })
    }

    async fn set(&self, mode: DnsOverTlsMode) -> Result<(), BackendError> {
        let resolved = self.resolved().await?;
        let call = async {
            let mode = mode.resolved_mode();
            match resolved.set_link_dns_over_tls(self.ifindex, mode).await {
                // resolved checks this before it asks for authorization.
                Err(zbus::Error::MethodError(name, ..)) if name.as_str() == LINK_BUSY => {
                    Err(BackendError::ManagedByNetworkd)
                }
                result => result.map_err(refusal),
            }
        };
        within(RESOLVED, self.timeouts.authorize, call).await
    }

    /// The mode in use once `wanted` has lasted for a moment, or any other mode that is in use
    /// instead. networkd can take over the link in that time, and resolved then drops `wanted`.
    async fn settled_mode(&self, wanted: DnsOverTlsMode) -> Result<String, BackendError> {
        let started = Instant::now();
        loop {
            let mode = within(RESOLVED, self.timeouts.call, self.mode_in_use()).await?;
            if mode != wanted.resolved_mode() || started.elapsed() >= self.timeouts.settle {
                return Ok(mode);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// How the DNS settings of the link differ from those in `profile`, if they do.
    pub async fn difference(&self, profile: &Profile) -> Result<Option<String>, BackendError> {
        let mut wanted: Vec<Server> = profile
            .dns_servers
            .as_slice()
            .iter()
            .map(|server| (AF_INET, server.octets().to_vec()))
            .collect();
        if !wanted.is_empty() {
            // In any order. A server that is not in the profile could answer instead.
            let mut servers = self.servers().await?;
            for list in [&mut wanted, &mut servers] {
                list.sort_unstable();
                list.dedup();
            }
            if servers != wanted {
                return Ok(Some(format!("{RESOLVED} uses other DNS servers")));
            }
        }

        if profile.dns_over_tls != DnsOverTlsMode::Default {
            let in_use = self.mode_in_use().await?;
            if in_use != profile.dns_over_tls.resolved_mode() {
                let error = BackendError::OtherDnsOverTlsMode { in_use };
                return Ok(Some(error.to_string()));
            }
        }
        Ok(None)
    }

    async fn servers(&self) -> Result<Vec<Server>, BackendError> {
        self.own_link().await?.dns().await.map_err(unreadable)
    }

    async fn mode_in_use(&self) -> Result<String, BackendError> {
        let mode = self.own_link().await?.dns_over_tls().await;
        mode.map_err(unreadable)
    }

    /// Makes resolved try TLS again with the DNS servers it already knows. Only useful once it
    /// has the new mode.
    async fn reprobe_servers(&self) -> Result<(), BackendError> {
        let resolved = self.resolved().await?;
        let reset = resolved.reset_server_features().await;
        reset.map_err(refusal).map_err(|error| {
            BackendError::UnconfirmedDnsOverTls(format!("queries may stay unencrypted, {error}"))
        })
    }

    /// Fails unless ordinary lookups go to this link, and every DNS server that resolved
    /// could ask is asked over TLS only. To be called once the link has the strict mode.
    ///
    /// Which one it asks depends on the name, and it can be several at once. So a server with a
    /// weaker mode counts, even if it is only used for some names.
    ///
    /// If the servers in `memory` matter, polkit may ask for a password, without a time limit.
    pub async fn require_encrypted_lookups(
        &self,
        bus: &Bus,
        interface: &str,
        memory: &ServerMemory,
    ) -> Result<(), BackendError> {
        self.wait_until_used(interface).await?;
        if memory.may_have_one_of(&self.servers().await?) {
            self.reprobe_servers().await?;
        }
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

fn refusal(error: zbus::Error) -> BackendError {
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
    dbus_service_error(RESOLVED, error)
}
