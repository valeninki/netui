pub mod bus;
pub mod helper;
pub mod iwd;
pub mod kept;
pub mod networkd;
pub mod profile;
pub mod resolved;
mod signals;
pub mod stored;
pub mod unkept;
mod wifi_listener;
pub mod wpa_supplicant;

use async_trait::async_trait;
use netui_helper::{Invalid, bus_error};
use std::{collections::BTreeMap, fmt::Display, io, time::Duration};
use thiserror::Error;
use tokio::sync::mpsc;
use zbus::{
    Connection, OwnedObjectPath,
    fdo::DBusProxy,
    names::{OwnedUniqueName, WellKnownName},
};

use crate::{
    event::{BackendEvent, Source},
    model::{NetworkId, NetworkInterface, WifiNetwork, WifiService},
    secret::Secret,
};

pub use netui_helper::DnsOverTlsMode;
pub use wifi_listener::spawn as spawn_wifi_listener;

use bus::{BUS, Bus, Cancel, Timeouts};
use signals::name_owner;

const AUTHORIZATION_REQUIRED: &str = "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired";
const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
/// The bus says so if a service ends before it has answered a call.
const NO_REPLY: &str = "org.freedesktop.DBus.Error.NoReply";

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

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("{service} is unavailable")]
    ServiceUnavailable { service: String },
    #[error("backend operation is not available: {0}")]
    Unavailable(String),
    /// iwd is running, but there is no adapter, or it is switched off.
    #[error("iwd has no Wi-Fi adapter to use")]
    NoStation,
    #[error("backend operation failed: {0}")]
    Operation(String),
    /// A service answered with an error. `text` is what to tell the user, and starts with `name`.
    #[error("backend operation failed: {text}")]
    Reply { name: String, text: String },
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
    /// The undo for a mode that resolved takes without networkd is for Wi-Fi only.
    #[error("systemd-networkd does not manage {interface}, so netui cannot apply a profile there")]
    UnmanagedEthernet { interface: String },
    #[error("systemd-networkd manages the link by now, connect again")]
    ManagedByNetworkd,
    #[error("{interface} is no longer connected to {ssid}")]
    ConnectionLost { interface: String, ssid: String },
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
    /// The same if polkit did not allow it, so the helper did nothing.
    #[error("{0}")]
    HelperRefused(String),
    /// The link may have the mode or not. This is why netui cannot tell.
    #[error("{0}")]
    UnknownDnsOverTls(String),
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
        self.is_timeout()
            || matches!(
                self,
                Self::UnconfirmedDnsOverTls(_) | Self::UnknownDnsOverTls(_) | Self::HelperVanished
            )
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
    /// Asks for a scan. It is no error if the service scans already.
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

impl WifiService {
    const ALL: [Self; 2] = [Self::Iwd, Self::WpaSupplicant];

    fn label(self) -> &'static str {
        match self {
            Self::Iwd => "iwd",
            Self::WpaSupplicant => "wpa_supplicant",
        }
    }

    fn bus_name(self) -> WellKnownName<'static> {
        WellKnownName::from_static_str_unchecked(match self {
            Self::Iwd => "net.connman.iwd",
            Self::WpaSupplicant => "fi.w1.wpa_supplicant1",
        })
    }
}

pub enum ActiveWifiBackend {
    Iwd(iwd::IwdBackend),
    WpaSupplicant(wpa_supplicant::WpaSupplicantBackend),
}

impl ActiveWifiBackend {
    fn new(
        service: WifiService,
        owner: OwnedUniqueName,
        connection: Connection,
        timeouts: Timeouts,
    ) -> Self {
        match service {
            WifiService::Iwd => Self::Iwd(iwd::IwdBackend::new(connection, owner, timeouts)),
            WifiService::WpaSupplicant => {
                Self::WpaSupplicant(wpa_supplicant::WpaSupplicantBackend::new(connection, owner))
            }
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

/// Whether another network with the name of `network` is still saved, for example one with another
/// security type. The two would share their profile, see [`crate::model::ConfigTarget`].
pub async fn has_saved_namesake(bus: &Bus, network: &WifiNetwork) -> Result<bool, BackendError> {
    match running_wifi_backend(bus, bus.timeouts.call).await? {
        ActiveWifiBackend::Iwd(backend) => backend.has_saved_namesake(network).await,
        ActiveWifiBackend::WpaSupplicant(backend) => backend.has_saved_namesake(network).await,
    }
}

/// The adapter of iwd that has the name `interface`.
pub async fn iwd_adapter(bus: &Bus, interface: &str) -> Result<OwnedObjectPath, BackendError> {
    let adapter = match running_wifi_backend(bus, bus.timeouts.call).await? {
        ActiveWifiBackend::Iwd(backend) => backend.adapter(interface).await?,
        ActiveWifiBackend::WpaSupplicant(_) => None,
    };
    adapter.ok_or_else(|| {
        BackendError::Unavailable(format!("iwd does not list the adapter {interface}"))
    })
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

/// Fails unless the adapter of `network` is connected to it right now. It can leave at any time,
/// and join another network by itself.
pub async fn require_connection(bus: &Bus, network: &WifiNetwork) -> Result<(), BackendError> {
    let is_connected = match running_wifi_backend(bus, bus.timeouts.call).await? {
        ActiveWifiBackend::Iwd(backend) => backend.is_connected(network).await?,
        ActiveWifiBackend::WpaSupplicant(_) => {
            return Err(BackendError::Unavailable(
                "netui needs iwd for the profiles of networks, and this one is connected through \
                 wpa_supplicant"
                    .into(),
            ));
        }
    };
    if is_connected {
        return Ok(());
    }
    Err(BackendError::ConnectionLost {
        interface: network.objects.interface.clone(),
        ssid: network.ssid.clone(),
    })
}

/// Whether iwd says in time that `interface` is connected to another network than `ssid`. `false`
/// if it does not name any.
pub async fn is_on_another_network(bus: &Bus, interface: &str, ssid: &[u8]) -> bool {
    // If netui is ending, the rest of the time is for resolved.
    let limit = bus.timeouts.exit / 2;
    let connected = tokio::time::timeout(limit, connected_ssid(bus, interface));
    matches!(connected.await, Ok(Ok(Some(connected))) if connected != ssid)
}

/// The name of the network that `interface` is connected to, as it was broadcast. `None` does not
/// mean that it has left one, see [`iwd::IwdBackend::connected_ssid`].
async fn connected_ssid(bus: &Bus, interface: &str) -> Result<Option<Vec<u8>>, BackendError> {
    match running_wifi_backend(bus, bus.timeouts.call).await? {
        ActiveWifiBackend::Iwd(backend) => backend.connected_ssid(interface).await,
        ActiveWifiBackend::WpaSupplicant(_) => {
            Err(BackendError::Unavailable("iwd is not running".into()))
        }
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
    let mut owners = wifi_service_owners(&connection, bus.timeouts.call).await?;
    Ok(owners
        .pop_first()
        .map(|(service, owner)| ActiveWifiBackend::new(service, owner, connection, bus.timeouts)))
}

/// The Wi-Fi services that are running, with their connections to the bus. netui uses the first.
async fn wifi_service_owners(
    connection: &Connection,
    limit: Duration,
) -> Result<BTreeMap<WifiService, OwnedUniqueName>, BackendError> {
    let dbus = DBusProxy::new(connection).await.map_err(dbus_error)?;
    let mut owners = BTreeMap::new();
    for service in WifiService::ALL {
        if let Some(owner) = name_owner(&dbus, service.bus_name(), limit).await? {
            owners.insert(service, owner);
        }
    }
    Ok(owners)
}

/// The error of a call to `service`, which may be that it did not answer in time.
pub(crate) fn call_error(service: &str, error: impl Into<zbus::Error>) -> BackendError {
    match error.into() {
        zbus::Error::InputOutput(error) if error.kind() == io::ErrorKind::TimedOut => {
            BackendError::no_answer(service)
        }
        error => {
            let text = bus_error::text(&error);
            match bus_error::reply(&error) {
                Some((name, _)) => BackendError::Reply {
                    name: name.to_string(),
                    text,
                },
                None => BackendError::Operation(text),
            }
        }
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
    use netui_helper::file;
    use proptest::prelude::*;

    use super::{BackendError, NetworkRows, add_network, dbus_service_error};
    use crate::{
        behavior_tests::{connected, known, open, secured},
        model::{Ipv4Method, WifiConfig, WifiNetwork, WifiSecurity},
        strategies::{base, config, dns_over_tls, ip, link, text},
    };

    /// An address, or something like one.
    fn typed_ip() -> impl Strategy<Value = String> {
        prop_oneof![
            6 => ip().prop_map(|ip| ip.to_string()),
            1 => "[0-9. /]{0,16}",
            1 => text(8),
        ]
    }

    proptest! {
        #![proptest_config(config())]

        /// The helper reads a file with the same rules.
        #[test]
        fn the_helper_understands_what_the_editor_accepts(
            is_static in any::<bool>(),
            address in typed_ip(),
            prefix in prop_oneof![4 => (0..=33_u8).prop_map(|p| p.to_string()), 1 => text(4)],
            is_near in any::<bool>(),
            gateway in typed_ip(),
            servers in prop::collection::vec(typed_ip(), 0..=9),
            separator in "[, ;]{1,2}",
            dns_over_tls in dns_over_tls(),
            link in link(),
            base in base(),
        ) {
            // Two random addresses are hardly ever in one subnet.
            let gateway = match address.parse::<std::net::Ipv4Addr>() {
                Ok(address) if is_near => {
                    std::net::Ipv4Addr::from_bits(address.to_bits() ^ 1).to_string()
                }
                _ => gateway,
            };
            let typed = WifiConfig {
                ipv4_method: if is_static { Ipv4Method::Static } else { Ipv4Method::Dhcp },
                ip_address: format!("{address}/{prefix}"),
                gateway,
                dns_servers: servers.join(&separator),
                dns_over_tls,
            };

            if let Ok(profile) = typed.profile() {
                prop_assert_eq!(profile.address.is_some(), is_static);
                let written = file::write(&link, &profile, base);
                prop_assert_eq!(file::read(&written), Ok((link, profile)));
            }
        }
    }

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
