//! What netui shows and acts on: networks, links, what the editor holds and targets.

use netui_helper::{
    DnsOverTlsMode, DnsServers, InterfaceName, Invalid, Link, Profile, Ssid, StaticAddress,
};
use std::{borrow::Cow, net::IpAddr};
use thiserror::Error;
use zbus::OwnedObjectPath;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiNetwork {
    /// For messages and display. Lossy if the name is not UTF-8.
    pub ssid: String,
    /// The name as it was broadcast.
    pub ssid_bytes: Vec<u8>,
    pub signal_strength: u8,
    pub security: WifiSecurity,
    pub connected: bool,
    pub objects: NetworkObjects,
}

impl WifiNetwork {
    pub fn is_known(&self) -> bool {
        self.objects.profile.is_some()
    }

    /// Why netui cannot connect to it, if that is clear before trying. To be asked first, so that
    /// nobody types a password for nothing.
    pub fn cannot_join(&self) -> Option<String> {
        // Begins with what a narrow footer must not cut off.
        if self.objects.service == WifiService::WpaSupplicant {
            Some(
                "Not supported: connecting through wpa_supplicant. netui needs iwd for that".into(),
            )
        } else if self.security == WifiSecurity::WpaEnterprise && !self.is_known() {
            Some(format!(
                "Not supported: 802.1X without a saved profile. iwd needs one for {}",
                self.ssid
            ))
        } else {
            None
        }
    }

    pub fn id(&self) -> NetworkId {
        NetworkId {
            ssid: self.ssid_bytes.clone(),
            security: self.security,
        }
    }
}

/// What makes a network the same one in every refresh. Each has one row in the list.
///
/// The D-Bus objects cannot serve for this: they change when another adapter or access
/// point becomes the better one for the same network.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NetworkId {
    ssid: Vec<u8>,
    security: WifiSecurity,
}

/// The D-Bus objects behind one row.
///
/// Actions use these and never look a network up by name, because any access point can
/// broadcast any name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkObjects {
    /// The one that has these objects.
    pub service: WifiService,
    /// The adapter: an iwd station or a wpa_supplicant interface.
    pub adapter: OwnedObjectPath,
    /// The kernel's name for the adapter.
    pub interface: String,
    /// The network as that adapter sees it: an iwd network or a wpa_supplicant BSS.
    pub network: OwnedObjectPath,
    /// The saved profile that belongs to this network, if there is one.
    pub profile: Option<OwnedObjectPath>,
}

/// The security types iwd tells apart. Both backends use them, because together with the
/// SSID they decide which access points are one network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WifiSecurity {
    Open,
    Wep,
    WpaPersonal,
    WpaEnterprise,
    Unknown,
}

impl WifiSecurity {
    pub fn is_secure(self) -> bool {
        !matches!(self, Self::Open)
    }
}

/// A Wi-Fi service that netui can use. If both are running, it uses the first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WifiService {
    Iwd,
    WpaSupplicant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ipv4Method {
    Dhcp,
    Static,
}

/// Why what was typed in the editor is no profile.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("IP address must include a CIDR prefix, for example 192.0.2.10/24")]
    MissingPrefix,
    #[error("IP address must be valid IPv4")]
    Address,
    #[error("Gateway must be valid IPv4")]
    Gateway,
    #[error("DNS server {0:?} must be valid IPv4")]
    DnsServer(String),
    /// The rules that the root helper applies as well.
    #[error(transparent)]
    Invalid(#[from] Invalid),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiConfig {
    pub ipv4_method: Ipv4Method,
    pub ip_address: String,
    pub gateway: String,
    pub dns_servers: String,
    pub dns_over_tls: DnsOverTlsMode,
}

impl Default for WifiConfig {
    fn default() -> Self {
        Self {
            ipv4_method: Ipv4Method::Dhcp,
            ip_address: String::new(),
            gateway: String::new(),
            dns_servers: String::new(),
            dns_over_tls: DnsOverTlsMode::Default,
        }
    }
}

impl WifiConfig {
    /// What the editor shows for `profile`, if that gives the same profile back. Nothing else
    /// may be shown as if it were the profile.
    pub fn showing(profile: &Profile) -> Option<Self> {
        let (ipv4_method, ip_address, gateway) = match profile.address {
            Some(address) => (
                Ipv4Method::Static,
                format!("{}/{}", address.address(), address.prefix()),
                address.gateway().to_string(),
            ),
            None => (Ipv4Method::Dhcp, String::new(), String::new()),
        };
        let servers = profile.dns_servers.as_slice().iter();
        let config = Self {
            ipv4_method,
            ip_address,
            gateway,
            dns_servers: servers
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            dns_over_tls: profile.dns_over_tls,
        };
        (config.profile().ok().as_ref() == Some(profile)).then_some(config)
    }

    pub fn dns_server_list(&self) -> Result<Vec<std::net::Ipv4Addr>, ConfigError> {
        self.dns_servers
            .split(',')
            .map(str::trim)
            .filter(|server| !server.is_empty())
            .map(|server| {
                server
                    .parse()
                    .map_err(|_| ConfigError::DnsServer(server.into()))
            })
            .collect()
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.profile().map(drop)
    }

    /// The profile that the typed text describes. The root helper applies the same rules.
    pub fn profile(&self) -> Result<Profile, ConfigError> {
        let dns_servers = DnsServers::new(self.dns_server_list()?)?;
        let address = match self.ipv4_method {
            Ipv4Method::Dhcp => None,
            Ipv4Method::Static => Some(self.static_address()?),
        };

        Ok(Profile {
            address,
            dns_servers,
            dns_over_tls: self.dns_over_tls,
        })
    }

    fn static_address(&self) -> Result<StaticAddress, ConfigError> {
        let (address, prefix) = self
            .ip_address
            .split_once('/')
            .ok_or(ConfigError::MissingPrefix)?;
        let address = address.parse().map_err(|_| ConfigError::Address)?;
        let prefix = prefix.parse().map_err(|_| Invalid::Prefix)?;
        let gateway = self.gateway.parse().map_err(|_| ConfigError::Gateway)?;

        Ok(StaticAddress::new(address, prefix, gateway)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterface {
    pub name: String,
    pub operational_state: OperationalState,
    pub carrier: bool,
    pub ip_addresses: Vec<IpAddr>,
    /// An Ethernet port. Virtual links are not, although some have the same type.
    pub is_wired: bool,
    pub is_wireless: bool,
    pub is_loopback: bool,
}

/// The names are networkd's, see `networkctl(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationalState {
    Unknown,
    Missing,
    Off,
    NoCarrier,
    Dormant,
    /// It has a carrier, but one of the links in it has none.
    DegradedCarrier,
    /// It has a carrier and no address.
    Carrier,
    Degraded,
    /// It works as a part of another link, such as a bridge.
    Enslaved,
    Routable,
}

/// What a profile belongs to. networkd cannot tell Wi-Fi networks apart by their security, so
/// those with one name share a profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConfigTarget {
    Ethernet {
        interface: String,
    },
    Wifi {
        interface: String,
        /// The name as it was broadcast.
        ssid: Vec<u8>,
    },
}

impl ConfigTarget {
    /// The raw name. Sanitize it before drawing it.
    pub fn display_name(&self) -> Cow<'_, str> {
        match self {
            Self::Ethernet { interface } => interface.into(),
            Self::Wifi { ssid, .. } => String::from_utf8_lossy(ssid),
        }
    }

    pub fn interface(&self) -> &str {
        match self {
            Self::Ethernet { interface } | Self::Wifi { interface, .. } => interface,
        }
    }

    /// Fails if networkd could not match the names literally.
    pub fn link(&self) -> Result<Link, Invalid> {
        Ok(match self {
            Self::Ethernet { interface } => Link::Ethernet {
                interface: InterfaceName::new(interface)?,
            },
            Self::Wifi { interface, ssid } => Link::Wifi {
                interface: InterfaceName::new(interface)?,
                ssid: Ssid::new(ssid)?,
            },
        })
    }

    /// What a profile for `link` is for.
    pub fn of_link(link: &Link) -> Self {
        match link {
            Link::Ethernet { interface } => Self::Ethernet {
                interface: interface.as_str().into(),
            },
            Link::Wifi { interface, ssid } => Self::Wifi {
                interface: interface.as_str().into(),
                ssid: ssid.as_str().as_bytes().to_vec(),
            },
        }
    }
}

/// What a link has to use, on Wi-Fi while it is connected to one network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantedProfile {
    pub target: ConfigTarget,
    pub profile: Profile,
    /// The network that stays connected while its profile is applied at once. `None` on Ethernet,
    /// and for a network that netui joins.
    pub connected: Option<WifiNetwork>,
    /// The one that was kept before, if netui knows it.
    pub kept: Option<Profile>,
    /// Whether it has to be applied and kept first.
    pub is_changed: bool,
    /// Nobody has saved anything for the network, and an undo has failed or may have. So it is not
    /// known what the link uses, and netui leaves it alone.
    pub is_uncertain: bool,
    /// The user has saved the default settings, but netui does not know what was kept before it
    /// was started, if that was a mode or a profile that it could not read. So it has to look
    /// whether `is_changed` is true.
    pub may_replace: bool,
    /// Whether the user has saved it. Otherwise it is netui's own choice for the network.
    pub is_chosen: bool,
    /// If nothing was saved for this adapter: another one with settings for this network.
    pub elsewhere: Option<String>,
}
