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
    collections::HashMap,
    future::Future,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use netui_helper::{Profile, bus_error};
use tokio::fs;
use zbus::{
    Connection, OwnedObjectPath,
    fdo::DBusProxy,
    names::{OwnedUniqueName, WellKnownName},
    proxy,
    proxy::CacheProperties,
};

use super::{
    ACCESS_DENIED, AUTHORIZATION_REQUIRED, BackendError, DnsOverTlsMode, NO_REPLY,
    bus::{Bus, Timeouts, within},
    dbus_service_error,
    kept::KeptMode,
    no_polkit_agent,
    signals::name_owner,
};
use crate::model::WifiNetwork;

pub(super) const RESOLVED: &str = "systemd-resolved";
const RESOLVED_NAME: &str = "org.freedesktop.resolve1";
const LINK_BUSY: &str = "org.freedesktop.resolve1.LinkBusy";
const NO_SUCH_LINK: &str = "org.freedesktop.resolve1.NoSuchLink";
const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";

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

/// What resolved can be told about a link. Others than netui also use modes that
/// [`DnsOverTlsMode`] does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkMode(&'static str);

impl LinkMode {
    /// The global mode applies.
    pub const UNSET: Self = Self("");

    pub fn parse(mode: &str) -> Option<Self> {
        let known = ["", "no", "opportunistic", "yes"];
        known.into_iter().find(|known| *known == mode).map(Self)
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }
}

impl From<DnsOverTlsMode> for LinkMode {
    fn from(mode: DnsOverTlsMode) -> Self {
        Self(mode.resolved_mode())
    }
}

/// What netui has done to the mode of an adapter.
#[derive(Debug, Clone)]
pub(super) struct Changed {
    pub interface: String,
    /// If the interface is removed and comes back, it has another one, and no mode.
    pub ifindex: i32,
    /// The mode from before the first change.
    pub original: LinkMode,
    /// The name of the network that `mode` is for, as it was broadcast.
    pub ssid: Vec<u8>,
    pub mode: LinkMode,
}

/// The adapters whose mode netui has changed through resolved and not reset since.
#[derive(Debug, Clone, Default)]
pub struct ChangedAdapters(Arc<Mutex<HashMap<OwnedObjectPath, Changed>>>);

impl ChangedAdapters {
    pub fn contains(&self, adapter: &OwnedObjectPath) -> bool {
        self.adapters().contains_key(adapter)
    }

    /// The interfaces that have got a mode for `ssid`. See [`Self::owner`] for whether that still
    /// holds.
    pub fn interfaces(&self, ssid: &[u8]) -> Vec<String> {
        let adapters = self.adapters();
        let changed = adapters.values().filter(|changed| changed.ssid == ssid);
        changed.map(|changed| changed.interface.clone()).collect()
    }

    /// The name of the network that `link` has got its mode for, if it still has that one.
    pub async fn owner(&self, link: &DnsLink) -> Result<Option<Vec<u8>>, BackendError> {
        let changed = self.adapters().values().find_map(|changed| {
            let is_set = changed.ifindex == link.ifindex() && changed.mode != LinkMode::UNSET;
            is_set.then(|| changed.clone())
        });
        let Some(changed) = changed else {
            return Ok(None);
        };
        let is_there = link.is_set_to(changed.mode).await?;
        Ok(is_there.then_some(changed.ssid))
    }

    pub(super) fn get(&self, adapter: &OwnedObjectPath) -> Option<Changed> {
        self.adapters().get(adapter).cloned()
    }

    /// Replaces what is known about `adapter`. `None` if netui has not changed it, or has reset it.
    pub(super) fn set(&self, adapter: &OwnedObjectPath, changed: Option<Changed>) {
        match changed {
            Some(changed) => self.adapters().insert(adapter.clone(), changed),
            None => self.adapters().remove(adapter),
        };
    }

    fn adapters(&self) -> MutexGuard<'_, HashMap<OwnedObjectPath, Changed>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A mode for the adapter of a network that resolved was not told yet.
///
/// Preparing it takes a while, but changes nothing, so it can be dropped at any time. Once it is
/// sent, someone can allow it.
pub struct ModeChange {
    bus: Bus,
    changed: ChangedAdapters,
    link: DnsLink,
    adapter: OwnedObjectPath,
    interface: String,
    ssid: Vec<u8>,
    mode: DnsOverTlsMode,
    /// The mode from before netui changed it for any network.
    original: LinkMode,
}

impl ModeChange {
    pub async fn prepare(
        bus: &Bus,
        changed: &ChangedAdapters,
        network: &WifiNetwork,
        mode: DnsOverTlsMode,
    ) -> Result<Self, BackendError> {
        let (adapter, interface) = (&network.objects.adapter, &network.objects.interface);
        let link = DnsLink::open(bus, interface).await?;
        let original = match changed.get(adapter) {
            Some(changed) => changed.original,
            // An earlier netui can have changed it.
            None => match KeptMode::find(bus, interface).await? {
                Some(kept) => kept.original,
                None => link.own_mode().await?,
            },
        };
        Ok(Self {
            bus: bus.clone(),
            changed: changed.clone(),
            link,
            adapter: adapter.clone(),
            interface: interface.clone(),
            ssid: network.ssid_bytes.clone(),
            mode,
            original,
        })
    }

    /// Fails if networkd manages the link: the mode then belongs into the profile. `is_kept` is
    /// whether the user has kept the mode before, so that it stays if netui ends.
    ///
    /// `Ok` for [`DnsOverTlsMode::Strict`] means that every lookup resolved sends to a DNS server
    /// is encrypted, and that ordinary ones go to this link. If the mode was accepted, but netui
    /// cannot tell that much, the error is [`BackendError::is_unconfirmed`]. For the others, `Ok`
    /// means that resolved uses the mode. That of a reset is the global one, or what networkd
    /// has set if it manages the link by now.
    ///
    /// All of this is as it was when this returns, and can change at any time.
    pub async fn send(self, is_kept: bool) -> Result<(), BackendError> {
        let Self {
            bus,
            changed,
            link,
            adapter,
            interface,
            ssid,
            mode,
            original,
        } = self;
        // Before the call, because this task can be ended while polkit is still asking, and the
        // answer then can still count.
        let before = changed.get(&adapter);
        // Until a reset has worked, the mode is still that of the network it was set for.
        if before.is_none() || mode != DnsOverTlsMode::Default {
            let change = Changed {
                interface: interface.clone(),
                ifindex: link.ifindex(),
                original,
                ssid: ssid.clone(),
                mode: mode.into(),
            };
            changed.set(&adapter, Some(change));
        }
        let is_managed = match link.set(mode.into()).await {
            Ok(()) => false,
            // networkd has taken over the link since, and resolved has dropped what it was told.
            Err(BackendError::ManagedByNetworkd) if mode == DnsOverTlsMode::Default => true,
            Err(error) => {
                if !error.is_unconfirmed() {
                    changed.set(&adapter, before);
                }
                return Err(error);
            }
        };

        // It was accepted, so from here on it may be in use whatever goes wrong.
        if mode == DnsOverTlsMode::Default {
            // If this fails, netui has to try again later.
            if !is_managed {
                let reset = link.require_mode(LinkMode::UNSET).await;
                reset.map_err(|error| match error {
                    BackendError::OtherDnsOverTlsMode { .. } => error,
                    error => BackendError::UnknownDnsOverTls(error.to_string()),
                })?;
            }
            changed.set(&adapter, None);
            KeptMode::forget(&bus, &interface);
            return Ok(());
        }
        if is_kept {
            let kept = KeptMode {
                ifindex: link.ifindex(),
                ssid,
                mode: mode.into(),
                original,
            };
            // It was written before, when the user kept the mode, and netui has said so if that
            // failed.
            let _ = kept.write(&bus, &interface);
        }
        let in_use = link.settled_mode(mode.into()).await;
        let in_use = in_use.map_err(BackendError::into_unconfirmed)?;
        if in_use != mode.resolved_mode() {
            return Err(BackendError::OtherDnsOverTlsMode { in_use });
        }
        if mode == DnsOverTlsMode::Strict {
            // resolved starts over with the servers by itself.
            let memory = ServerMemory::Empty;
            let encrypted = link
                .require_encrypted_lookups(&bus, &interface, &memory, bus.timeouts.call)
                .await;
            encrypted.map_err(BackendError::into_unconfirmed)?;
        }
        Ok(())
    }
}

/// Fails unless `interface` has the mode right now.
pub async fn require_mode(
    bus: &Bus,
    interface: &str,
    mode: DnsOverTlsMode,
) -> Result<(), BackendError> {
    let link = DnsLink::open(bus, interface).await?;
    link.require_mode(mode.into()).await
}

/// Why no ordinary lookup goes to the DNS servers of `interface`, so that they and its mode are
/// without effect. `None` if some do. Changes nothing. The link has until `patience` is over to
/// get a DNS server.
pub async fn find_bypass(
    bus: &Bus,
    interface: &str,
    patience: Duration,
) -> Result<Option<String>, BackendError> {
    let link = DnsLink::open(bus, interface).await?;
    // DHCP comes after joining, and can bring domains for this link.
    link.wait_for_servers(patience).await?;
    let lookups = within(RESOLVED, bus.timeouts.call, link.lookups(bus)).await?;
    Ok(lookups.bypass(interface))
}

/// The address family and the address of a DNS server.
type Server = (i32, Vec<u8>);

/// What of the DNS settings of a link is not that of a profile.
#[derive(Debug, PartialEq, Eq)]
pub struct Difference {
    /// The link has other DNS servers.
    pub servers: bool,
    /// The mode that the link has, if it is another one.
    pub mode: Option<String>,
}

impl Difference {
    pub fn servers_text() -> String {
        format!("{RESOLVED} uses other DNS servers")
    }

    pub fn mode_text(in_use: &str) -> String {
        let in_use = in_use.to_owned();
        BackendError::OtherDnsOverTlsMode { in_use }.to_string()
    }

    /// The servers first, because they are checked first.
    pub fn first_text(&self) -> String {
        match &self.mode {
            _ if self.servers => Self::servers_text(),
            Some(in_use) => Self::mode_text(in_use),
            None => String::new(),
        }
    }
}

/// Which DNS servers of a link resolved may have learned to use without TLS.
///
/// resolved goes on with that for a server for as long as the link has it, also if the link
/// joins another network with the same server and a stricter mode in between.
///
/// It does not matter whether netui has confirmed the strict mode on the link before. iwd can
/// have joined another network and come back since. The mode is then strict again, but resolved
/// goes on with plain DNS, and it does not say so.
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
    /// As it is now, before `interface` joins another network.
    pub async fn read(bus: &Bus, interface: &str) -> Self {
        let read = async {
            let link = DnsLink::open(bus, interface).await?;
            let servers = link.servers().await?;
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
    link_has_servers: bool,
    link_claims_every_name: bool,
    /// Whether the link gets the lookups that no domain claims.
    link_is_default_route: bool,
}

impl Lookups {
    /// Why no ordinary lookup goes to the link, if that is so.
    ///
    /// resolved asks the servers whose domain matches a name best. Those without a matching
    /// one are only asked if there are no such servers, and if they are a default route. The
    /// global servers always are one.
    fn bypass(&self, interface: &str) -> Option<String> {
        if self.link_has_servers && self.link_claims_every_name {
            return None;
        }
        let others: Vec<&str> = self
            .servers
            .iter()
            .filter(|servers| servers.claims_every_name)
            .map(|servers| servers.whose.as_str())
            .collect();
        if !others.is_empty() {
            let others = others.join(" and ");
            Some(format!("Domains=~. sends all lookups to {others}"))
        } else if !self.link_has_servers {
            Some(format!("{interface} has no DNS servers yet"))
        } else if !self.link_is_default_route {
            Some(format!(
                "{interface} is not a default route for DNS, so ordinary lookups do not use it"
            ))
        } else {
            None
        }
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

    pub(super) fn ifindex(&self) -> i32 {
        self.ifindex
    }

    /// What the link itself is set to. resolved only tells the mode in use, so a link that is
    /// set to the global mode looks like one that is not set. The effect is the same.
    pub async fn own_mode(&self) -> Result<LinkMode, BackendError> {
        let (in_use, global) = self.modes().await?;
        if in_use == global {
            return Ok(LinkMode::UNSET);
        }
        LinkMode::parse(&in_use).ok_or_else(|| {
            BackendError::Unavailable(format!("{RESOLVED} uses the unknown mode {in_use:?}"))
        })
    }

    /// Whether the mode in use is the one that the link has if it is set to `mode`.
    pub(super) async fn is_set_to(&self, mode: LinkMode) -> Result<bool, BackendError> {
        let (in_use, global) = self.modes().await?;
        Ok(if mode == LinkMode::UNSET {
            in_use == global
        } else {
            in_use == mode.as_str()
        })
    }

    /// Whether the link has `mode` now or gets it within a moment.
    pub(super) async fn gets_mode(&self, mode: LinkMode) -> Result<bool, BackendError> {
        let started = Instant::now();
        loop {
            let is_set = self.is_set_to(mode).await?;
            if is_set || started.elapsed() >= self.timeouts.settle {
                return Ok(is_set);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Fails unless the link has `mode` right now, see [`Self::is_set_to`].
    pub(super) async fn require_mode(&self, mode: LinkMode) -> Result<(), BackendError> {
        if self.is_set_to(mode).await? {
            return Ok(());
        }
        let in_use = within(RESOLVED, self.timeouts.call, self.mode_in_use()).await?;
        Err(BackendError::OtherDnsOverTlsMode { in_use })
    }

    /// The mode in use, and the global one.
    async fn modes(&self) -> Result<(String, String), BackendError> {
        within(RESOLVED, self.timeouts.call, async {
            let in_use = self.mode_in_use().await?;
            let global = self.resolved().await?.dns_over_tls().await;
            Ok((in_use, global.map_err(unreadable)?))
        })
        .await
    }

    /// Goes back to a mode that the link had before. `Ok` does not say that lookups are
    /// encrypted, even if that mode is the strict one.
    pub(super) async fn restore(&self, before: LinkMode) -> Result<(), BackendError> {
        match self.set(before).await {
            // networkd has taken over the link since, and resolved has dropped what it was told.
            Err(BackendError::ManagedByNetworkd) => return Ok(()),
            result => result?,
        }
        if before == LinkMode::UNSET {
            return self.require_mode(before).await;
        }
        let in_use = self.settled_mode(before).await?;
        if in_use == before.as_str() {
            Ok(())
        } else {
            Err(BackendError::OtherDnsOverTlsMode { in_use })
        }
    }

    /// After a timeout, the link cannot be used any more.
    async fn set(&self, mode: LinkMode) -> Result<(), BackendError> {
        let resolved = self.resolved().await?;
        let call = self.authorized(resolved.set_link_dns_over_tls(self.ifindex, mode.as_str()));
        let result = within(RESOLVED, self.timeouts.authorize, call).await;
        if result.as_ref().is_err_and(BackendError::is_timeout) {
            // polkit may still be asking for a password, and that would make the call count
            // after all. It drops the question once the caller has left the bus, see
            // `polkit_backend_interactive_authority_system_bus_name_owner_changed` there.
            let _ = self.connection.clone().close().await;
        }
        result
    }

    /// Runs a call to resolved that polkit has to allow first.
    async fn authorized(
        &self,
        call: impl Future<Output = zbus::Result<()>>,
    ) -> Result<(), BackendError> {
        let before = self.owner().await?;
        let Err(error) = call.await else {
            return Ok(());
        };
        if !bus_error::is(&error, NO_REPLY) {
            return Err(refusal(error));
        }
        // The bus answers this if resolved ends, after it has taken away its name. But resolved
        // also passes it on if polkit has not answered within 25 seconds. See
        // `async_polkit_callback` in `src/shared/bus-polkit.c` of systemd.
        Err(BackendError::UnknownDnsOverTls(match self.owner().await {
            Ok(owner) if owner.is_some() && owner == before => {
                "no answer from polkit, maybe nobody typed the password in time".into()
            }
            Ok(_) => format!("{RESOLVED} ended without an answer"),
            Err(error) => error.to_string(),
        }))
    }

    /// The connection of resolved to the bus, or `None` if it is not running.
    async fn owner(&self) -> Result<Option<OwnedUniqueName>, BackendError> {
        let dbus = DBusProxy::new(&self.connection).await.map_err(unreadable)?;
        let name = WellKnownName::from_static_str_unchecked(RESOLVED_NAME);
        name_owner(&dbus, name, self.timeouts.call).await
    }

    /// The mode in use once `wanted` has lasted for a moment, or any other mode that is in use
    /// instead. networkd can take over the link in that time, and resolved then drops `wanted`.
    async fn settled_mode(&self, wanted: LinkMode) -> Result<String, BackendError> {
        let started = Instant::now();
        loop {
            let mode = within(RESOLVED, self.timeouts.call, self.mode_in_use()).await?;
            if mode != wanted.as_str() || started.elapsed() >= self.timeouts.settle {
                return Ok(mode);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// How the DNS settings of the link differ from those in `profile`, if they do.
    pub async fn difference(&self, profile: &Profile) -> Result<Option<Difference>, BackendError> {
        let mut wanted: Vec<Server> = profile
            .dns_servers
            .as_slice()
            .iter()
            .map(|server| (AF_INET, server.octets().to_vec()))
            .collect();
        let mut other_servers = false;
        if !wanted.is_empty() {
            // In any order. A server that is not in the profile could answer instead.
            let mut servers = self.servers().await?;
            for list in [&mut wanted, &mut servers] {
                list.sort_unstable();
                list.dedup();
            }
            other_servers = servers != wanted;
        }

        let mut other_mode = None;
        if profile.dns_over_tls != DnsOverTlsMode::Default {
            match self.mode_in_use().await {
                Ok(in_use) if in_use != profile.dns_over_tls.resolved_mode() => {
                    other_mode = Some(in_use);
                }
                Ok(_) => {}
                // The servers are reason enough.
                Err(_) if other_servers => {}
                Err(error) => return Err(error),
            }
        }
        let difference = Difference {
            servers: other_servers,
            mode: other_mode,
        };
        Ok((difference.servers || difference.mode.is_some()).then_some(difference))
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
        let reset = self.authorized(resolved.reset_server_features()).await;
        reset.map_err(|error| {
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
    /// The link has until `patience` is over to get lookups.
    pub async fn require_encrypted_lookups(
        &self,
        bus: &Bus,
        interface: &str,
        memory: &ServerMemory,
        patience: Duration,
    ) -> Result<(), BackendError> {
        self.wait_until_used(interface, patience).await?;
        if memory.may_have_one_of(&self.servers().await?) {
            self.reprobe_servers().await?;
        }
        let weaker = self.find_weaker_servers(bus, interface);
        within(RESOLVED, self.timeouts.call, weaker).await
    }

    /// Waits until ordinary lookups go to this link. Right after joining a network, it has no
    /// address and no DNS servers yet.
    async fn wait_until_used(
        &self,
        interface: &str,
        patience: Duration,
    ) -> Result<(), BackendError> {
        let started = Instant::now();
        loop {
            let link = self.own_link().await?;
            let has_servers = !link.dns().await.map_err(unreadable)?.is_empty();
            if has_servers && link.default_route().await.map_err(unreadable)? {
                return Ok(());
            }
            if started.elapsed() >= patience {
                return Err(BackendError::UnconfirmedDnsOverTls(if has_servers {
                    format!("ordinary lookups do not go to {interface}")
                } else {
                    format!("{interface} has no DNS servers yet")
                }));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn find_weaker_servers(&self, bus: &Bus, interface: &str) -> Result<(), BackendError> {
        let resolved = self.resolved().await?;
        let mode = resolved.resolv_conf_mode().await.map_err(unreadable)?;
        if !["stub", "static", "missing"].contains(&mode.as_str()) {
            return Err(BackendError::UnconfirmedDnsOverTls(format!(
                "programs may bypass {RESOLVED}, because /etc/resolv.conf is not its own"
            )));
        }

        let lookups = self.lookups(bus).await?;
        if let Some(reason) = lookups.bypass(interface) {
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

        let own_link = self.own_link().await?;
        let link_has_servers = !own_link.dns().await.map_err(unreadable)?.is_empty();
        let link_is_default_route = own_link.default_route().await.map_err(unreadable)?;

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
            link_has_servers,
            link_claims_every_name: claims_every_name(self.ifindex),
            link_is_default_route,
        })
    }

    async fn delegates(
        &self,
        resolved: &ResolvedManagerProxy<'_>,
    ) -> Result<Vec<OwnedObjectPath>, BackendError> {
        match resolved.list_delegates().await {
            Ok(delegates) => Ok(delegates.into_iter().map(|(_, path)| path).collect()),
            Err(error) if bus_error::is(&error, UNKNOWN_METHOD) => Ok(Vec::new()),
            Err(error) => Err(unreadable(error)),
        }
    }

    /// Waits for the link to have a DNS server, but not longer than `patience`.
    async fn wait_for_servers(&self, patience: Duration) -> Result<(), BackendError> {
        let started = Instant::now();
        loop {
            let servers = self.own_link().await?.dns().await;
            if !servers.map_err(unreadable)?.is_empty() || started.elapsed() >= patience {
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
                Err(error) if bus_error::is(&error, NO_SUCH_LINK) => Ok(None),
                Err(error) => Err(unreadable(error)),
            }
        });
        let Some(path) = path.await? else {
            return Ok(None);
        };
        let link = ResolvedLinkProxy::builder(&self.connection)
            .path(path)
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
    if let Some((name, _)) = bus_error::reply(&error) {
        match name.as_str() {
            // systemd answers the same in both cases.
            ACCESS_DENIED => {
                return BackendError::NotAuthorized("authorization denied or polkit not running");
            }
            AUTHORIZATION_REQUIRED => return no_polkit_agent(),
            // resolved checks this before it asks for authorization.
            LINK_BUSY => return BackendError::ManagedByNetworkd,
            _ => {}
        }
    }
    dbus_service_error(RESOLVED, error)
}
