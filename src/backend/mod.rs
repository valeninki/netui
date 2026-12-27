pub mod bus;
pub mod helper;
pub mod iwd;
pub mod kept;
pub mod networkd;
pub mod profile;
pub mod resolved;
pub mod unkept;
pub mod wpa_supplicant;

use async_trait::async_trait;
use netui_helper::{DnsServers, Invalid, Profile, StaticAddress, bus_error};
use std::{collections::BTreeMap, fmt::Display, io, net::IpAddr, time::Duration};
use thiserror::Error;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use zbus::{Connection, OwnedObjectPath, fdo::DBusProxy, names::BusName};

use crate::{
    app::{BackendEvent, Source},
    secret::Secret,
};

pub use netui_helper::DnsOverTlsMode;

use bus::{BUS, Bus, Cancel, Timeouts, within};

const AUTHORIZATION_REQUIRED: &str = "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ipv4Method {
    Dhcp,
    Static,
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
    pub fn dns_server_list(&self) -> Result<Vec<std::net::Ipv4Addr>, BackendError> {
        self.dns_servers
            .split(',')
            .map(str::trim)
            .filter(|server| !server.is_empty())
            .map(|server| {
                server.parse().map_err(|_| {
                    BackendError::Operation(format!("DNS server {server:?} must be valid IPv4"))
                })
            })
            .collect()
    }

    pub fn validate(&self) -> Result<(), BackendError> {
        self.profile().map(drop)
    }

    /// The profile that the typed text describes. The root helper applies the same rules.
    pub fn profile(&self) -> Result<Profile, BackendError> {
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

    fn static_address(&self) -> Result<StaticAddress, BackendError> {
        let (address, prefix) = self.ip_address.split_once('/').ok_or_else(|| {
            BackendError::Operation(
                "IP address must include a CIDR prefix, for example 192.0.2.10/24".into(),
            )
        })?;
        let address = address
            .parse()
            .map_err(|_| BackendError::Operation("IP address must be valid IPv4".into()))?;
        let prefix = prefix.parse().map_err(|_| Invalid::Prefix)?;
        let gateway = self
            .gateway
            .parse()
            .map_err(|_| BackendError::Operation("Gateway must be valid IPv4".into()))?;

        Ok(StaticAddress::new(address, prefix, gateway)?)
    }
}

impl WifiSecurity {
    pub fn is_secure(self) -> bool {
        !matches!(self, Self::Open)
    }
}

/// The rows of the network list.
pub(crate) type NetworkRows = BTreeMap<NetworkId, WifiNetwork>;

/// Adds a network to the list. If its row exists, the better of the two is kept whole, so
/// that a row only shows what is true of the objects its actions use.
pub(crate) fn add_network(rows: &mut NetworkRows, network: WifiNetwork) {
    let rank = |network: &WifiNetwork| {
        (
            network.connected,
            network.is_known(),
            network.signal_strength,
        )
    };

    rows.entry(network.id())
        .and_modify(|existing| {
            if rank(&network) > rank(existing) {
                *existing = network.clone();
            }
        })
        .or_insert(network);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterface {
    pub name: String,
    pub operational_state: OperationalState,
    pub carrier: bool,
    pub ip_addresses: Vec<IpAddr>,
    pub is_wired: bool,
    pub is_wireless: bool,
    pub is_loopback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationalState {
    Unknown,
    Off,
    NoCarrier,
    Dormant,
    Degraded,
    Routable,
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("{service} is unavailable")]
    ServiceUnavailable { service: String },
    #[error("backend operation is not available: {0}")]
    Unavailable(String),
    #[error("backend operation failed: {0}")]
    Operation(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("{0}")]
    NotAuthorized(&'static str),
    #[error("systemd-resolved uses the mode \"{in_use}\" instead")]
    OtherDnsOverTlsMode { in_use: String },
    /// Only networkd takes these settings.
    #[error(
        "systemd-networkd does not manage {interface}, so netui cannot set an address, gateway \
         or DNS servers"
    )]
    Unmanaged { interface: String },
    #[error("systemd-networkd manages the link by now, connect again")]
    ManagedByNetworkd,
    /// The link does not use its profile, and this is what is different.
    #[error("{0}")]
    ProfileNotInUse(String),
    #[error("netui-helper is not installed")]
    HelperMissing,
    /// It did nothing for the call, and undoes what is not kept.
    #[error("netui-helper is stopping")]
    HelperStopping,
    /// What it did for the call is not known.
    #[error("netui-helper ended without an answer")]
    HelperVanished,
    /// The reason that the helper gave.
    #[error("{0}")]
    Helper(String),
    /// The mode was accepted, but nothing shows that queries follow it.
    #[error("{0}")]
    UnconfirmedDnsOverTls(String),
    #[error("canceled")]
    Canceled,
    #[error("{service} did not confirm that it stopped, so it may still connect")]
    StopUnconfirmed { service: &'static str },
}

impl From<Invalid> for BackendError {
    fn from(error: Invalid) -> Self {
        Self::Operation(error.to_string())
    }
}

impl BackendError {
    fn no_answer(service: &str) -> Self {
        Self::Timeout(format!("{service} did not answer"))
    }

    pub fn is_service_unavailable(&self) -> bool {
        matches!(self, Self::ServiceUnavailable { .. })
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }

    /// Whether a setting may be in effect or not. After a timeout it can still happen, if
    /// polkit is still asking.
    pub fn is_unconfirmed(&self) -> bool {
        self.is_timeout() || matches!(self, Self::UnconfirmedDnsOverTls(_) | Self::HelperVanished)
    }

    fn into_unconfirmed(self) -> Self {
        match self {
            Self::UnconfirmedDnsOverTls(_) => self,
            error => Self::UnconfirmedDnsOverTls(error.to_string()),
        }
    }
}

/// Where the passphrase comes from if the Wi-Fi service asks for one.
pub enum Passphrase {
    /// The user has typed it already.
    Typed(Secret),
    /// The user is asked with [`BackendEvent::AskPassword`] while the service waits.
    Ask(mpsc::Sender<BackendEvent>),
}

#[cfg(test)]
impl From<&str> for Passphrase {
    fn from(text: &str) -> Self {
        Self::Typed(text.into())
    }
}

#[async_trait]
pub trait WifiBackend: Send + Sync {
    async fn scan(&self) -> Result<(), BackendError>;
    async fn get_networks(&self) -> Result<Vec<WifiNetwork>, BackendError>;
    /// Joins `network`. If the user cancels, or it takes too long, the service is told to
    /// give up as well. Otherwise it could still connect later.
    async fn initiate_connection(
        &self,
        network: &WifiNetwork,
        passphrase: Passphrase,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError>;
    async fn disconnect_network(&self, network: &WifiNetwork) -> Result<(), BackendError>;
    async fn forget_network(&self, network: &WifiNetwork) -> Result<(), BackendError>;
}

#[async_trait]
pub trait NetworkdManager: Send + Sync {
    async fn get_interfaces(&self) -> Result<Vec<NetworkInterface>, BackendError>;
}

pub enum ActiveWifiBackend {
    Iwd(iwd::IwdBackend),
    WpaSupplicant(wpa_supplicant::WpaSupplicantBackend),
}

impl ActiveWifiBackend {
    /// `actions_ended` is `App`'s count. See [`BackendEvent::WifiNetworksUpdated`].
    pub fn spawn_listener(
        &self,
        sender: mpsc::Sender<BackendEvent>,
        actions_ended: watch::Receiver<u64>,
    ) -> JoinHandle<()> {
        match self {
            Self::Iwd(backend) => backend.spawn_listener(sender, actions_ended),
            Self::WpaSupplicant(backend) => backend.spawn_listener(sender, actions_ended),
        }
    }
}

pub async fn initiate_connection(
    bus: &Bus,
    network: &WifiNetwork,
    passphrase: Passphrase,
    cancel: &mut Cancel,
) -> Result<(), BackendError> {
    // The backend applies the shorter limits itself. This one only has to outlast them, so
    // that the call that joins the network can still say how it ended.
    let Timeouts {
        call,
        join,
        cancel: stop,
        ..
    } = bus.timeouts;
    let backend = cancel
        .before(running_wifi_backend(bus, join + stop + call))
        .await?;

    backend
        .initiate_connection(network, passphrase, cancel)
        .await
}

/// If canceled, netui stops waiting. What the service was already asked to do may still
/// happen. The same goes for [`forget_network`].
pub async fn disconnect_network(
    bus: &Bus,
    network: &WifiNetwork,
    cancel: &mut Cancel,
) -> Result<(), BackendError> {
    let disconnect = async {
        running_wifi_backend(bus, bus.timeouts.call)
            .await?
            .disconnect_network(network)
            .await
    };
    cancel.before(disconnect).await
}

pub async fn forget_network(
    bus: &Bus,
    network: &WifiNetwork,
    cancel: &mut Cancel,
) -> Result<(), BackendError> {
    let forget = async {
        running_wifi_backend(bus, bus.timeouts.call)
            .await?
            .forget_network(network)
            .await
    };
    cancel.before(forget).await
}

/// Fails if the running Wi-Fi service cannot be used with a profile, so that nobody has to type
/// a password for nothing. `sets_ip` is whether the profile has an address or DNS servers.
pub async fn require_profile_support(bus: &Bus, sets_ip: bool) -> Result<(), BackendError> {
    match running_wifi_backend(bus, bus.timeouts.call).await? {
        ActiveWifiBackend::Iwd(backend) if sets_ip => backend.require_no_own_addresses().await,
        ActiveWifiBackend::Iwd(_) => Ok(()),
        ActiveWifiBackend::WpaSupplicant(_) => Err(wpa_supplicant::cannot_connect()),
    }
}

async fn running_wifi_backend(
    bus: &Bus,
    call_timeout: Duration,
) -> Result<ActiveWifiBackend, BackendError> {
    detect_wifi_backend(bus, call_timeout)
        .await?
        .ok_or_else(|| {
            BackendError::Unavailable("neither iwd nor wpa_supplicant is running".into())
        })
}

#[async_trait]
impl WifiBackend for ActiveWifiBackend {
    async fn scan(&self) -> Result<(), BackendError> {
        match self {
            Self::Iwd(backend) => backend.scan().await,
            Self::WpaSupplicant(backend) => backend.scan().await,
        }
    }

    async fn get_networks(&self) -> Result<Vec<WifiNetwork>, BackendError> {
        match self {
            Self::Iwd(backend) => backend.get_networks().await,
            Self::WpaSupplicant(backend) => backend.get_networks().await,
        }
    }

    async fn initiate_connection(
        &self,
        network: &WifiNetwork,
        passphrase: Passphrase,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        match self {
            Self::Iwd(backend) => {
                backend
                    .initiate_connection(network, passphrase, cancel)
                    .await
            }
            Self::WpaSupplicant(backend) => {
                backend
                    .initiate_connection(network, passphrase, cancel)
                    .await
            }
        }
    }

    async fn disconnect_network(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        match self {
            Self::Iwd(backend) => backend.disconnect_network(network).await,
            Self::WpaSupplicant(backend) => backend.disconnect_network(network).await,
        }
    }

    async fn forget_network(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        match self {
            Self::Iwd(backend) => backend.forget_network(network).await,
            Self::WpaSupplicant(backend) => backend.forget_network(network).await,
        }
    }
}

/// Finds the backend that is running. Calls on its connection fail after `call_timeout`.
pub async fn detect_wifi_backend(
    bus: &Bus,
    call_timeout: Duration,
) -> Result<Option<ActiveWifiBackend>, BackendError> {
    let connection = bus.connect(call_timeout).await?;
    let is_running = async |service| {
        let answer = service_has_owner(&connection, service);
        within(BUS, bus.timeouts.call, answer).await
    };

    if is_running(iwd::IWD_SERVICE).await? {
        return Ok(Some(ActiveWifiBackend::Iwd(
            iwd::IwdBackend::from_connection(connection, bus.timeouts),
        )));
    }

    if is_running(wpa_supplicant::WPA_SUPPLICANT_SERVICE).await? {
        return Ok(Some(ActiveWifiBackend::WpaSupplicant(
            wpa_supplicant::WpaSupplicantBackend::from_connection(connection),
        )));
    }

    Ok(None)
}

fn bus_name(name: &'static str) -> Result<BusName<'static>, BackendError> {
    BusName::try_from(name).map_err(generic_error)
}

pub(crate) async fn service_has_owner(
    connection: &Connection,
    service: &'static str,
) -> Result<bool, BackendError> {
    let dbus = DBusProxy::new(connection).await.map_err(dbus_error)?;
    dbus.name_has_owner(bus_name(service)?)
        .await
        .map_err(|error| call_error(BUS, error))
}

/// The error of a call to `service`, which may be that it did not answer in time.
pub(crate) fn call_error(service: &str, error: impl Into<zbus::Error>) -> BackendError {
    match error.into() {
        zbus::Error::InputOutput(error) if error.kind() == io::ErrorKind::TimedOut => {
            BackendError::no_answer(service)
        }
        error => BackendError::Operation(bus_error::text(&error)),
    }
}

/// `None` if reading an object failed, most likely because it has gone since it was listed.
///
/// A service that does not answer is still an error. Every object left to read would take
/// as long again, and then be missing from the result although it exists.
pub(crate) fn unless_gone<T>(result: Result<T, BackendError>) -> Result<Option<T>, BackendError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_timeout() => Err(error),
        Err(_) => Ok(None),
    }
}

/// Reports that the service did not answer. That also ends a scan, because `App` lets no
/// action start during one.
async fn send_no_answer(
    sender: &mpsc::Sender<BackendEvent>,
    source: Source,
    error: BackendError,
) -> bool {
    send_failure(sender, source, error.to_string()).await
        && sender
            .send(BackendEvent::WifiScanStateChanged(false))
            .await
            .is_ok()
}

async fn send_failure(sender: &mpsc::Sender<BackendEvent>, source: Source, error: String) -> bool {
    let event = BackendEvent::Failed { source, error };
    sender.send(event).await.is_ok()
}

pub(crate) fn dbus_service_error(service: &'static str, error: zbus::Error) -> BackendError {
    if is_service_unavailable_error(&error) {
        return BackendError::ServiceUnavailable {
            service: service.into(),
        };
    }

    call_error(service, error)
}

fn is_service_unavailable_error(error: &zbus::Error) -> bool {
    bus_error::reply(error).is_some_and(|(name, _)| {
        matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.Spawn.ServiceNotFound"
        )
    })
}

fn dbus_error(error: zbus::Error) -> BackendError {
    if is_service_unavailable_error(&error) {
        return BackendError::ServiceUnavailable {
            service: "D-Bus service".into(),
        };
    }

    call_error(BUS, error)
}

/// For [`AUTHORIZATION_REQUIRED`]. netui allows polkit to ask, so that error means that nobody is
/// there to do it.
fn no_polkit_agent() -> BackendError {
    BackendError::NotAuthorized("authorization needed, but no polkit agent is running")
}

fn no_saved_profile(network: &WifiNetwork) -> BackendError {
    BackendError::Unavailable(format!(
        "no saved profile exists for Wi-Fi network {:?}",
        network.ssid
    ))
}

fn generic_error(error: impl Display) -> BackendError {
    BackendError::Operation(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        BackendError, NetworkRows, WifiNetwork, WifiSecurity, add_network, dbus_service_error,
    };
    use crate::behavior_tests::{connected, known, open, secured};

    fn rows(found: impl IntoIterator<Item = WifiNetwork>) -> Vec<WifiNetwork> {
        let mut rows = NetworkRows::new();
        for network in found {
            add_network(&mut rows, network);
        }
        rows.into_values().collect()
    }

    /// The same network seen by a second adapter.
    fn on_second_adapter(mut network: WifiNetwork) -> WifiNetwork {
        network.objects.adapter = "/adapter/_2".try_into().expect("object path");
        network
    }

    #[test]
    fn one_network_on_two_adapters_is_the_row_of_the_better_one() {
        let cases = [
            // The connected one, so that Enter disconnects the adapter that is in use.
            (connected("home", 30), on_second_adapter(known("home", 90))),
            // The saved one, so that `d` finds the profile.
            (known("home", 30), on_second_adapter(secured("home", 90))),
            (secured("home", 90), on_second_adapter(secured("home", 30))),
        ];

        for (better, other) in cases {
            for found in [
                [better.clone(), other.clone()],
                [other.clone(), better.clone()],
            ] {
                assert_eq!(rows(found), std::slice::from_ref(&better));
            }
        }
    }

    #[test]
    fn different_names_stay_separate() {
        assert_eq!(rows([open("Home", 50), open("home", 50)]).len(), 2);
    }

    #[test]
    fn networks_with_one_name_stay_separate_if_their_security_differs() {
        let enterprise = WifiNetwork {
            security: WifiSecurity::WpaEnterprise,
            ..secured("Cafe", 70)
        };
        let expected = [open("Cafe", 100), secured("Cafe", 60), enterprise];

        assert_eq!(rows(expected.clone()), expected);
        assert_eq!(rows(expected.iter().rev().cloned()), expected);
    }

    #[test]
    fn names_that_only_look_the_same_as_text_stay_separate() {
        let mut found = NetworkRows::new();
        for ssid in [b"caf\xe8", b"caf\xe9"] {
            let network = WifiNetwork {
                ssid_bytes: ssid.to_vec(),
                ..secured(&String::from_utf8_lossy(ssid), 50)
            };
            add_network(&mut found, network);
        }

        assert_eq!(found.len(), 2);
    }

    #[test]
    fn maps_fdo_service_absence_to_a_clean_error() {
        for error in [
            zbus::fdo::Error::ServiceUnknown("missing".into()),
            zbus::fdo::Error::NameHasNoOwner("missing".into()),
            zbus::fdo::Error::SpawnServiceNotFound("missing".into()),
        ] {
            assert!(matches!(
                dbus_service_error(
                    "org.example.MissingService",
                    zbus::Error::FDO(Box::new(error))
                ),
                BackendError::ServiceUnavailable { .. }
            ));
        }
    }
}
