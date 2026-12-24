use std::{
    fmt::Display,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{sync::mpsc, task::JoinHandle};
use zbus::{Connection, fdo::PropertiesProxy, interface, proxy, zvariant::OwnedObjectPath};

use crate::app::BackendEvent;

use super::{
    BackendError, NetworkObjects, NetworkRows, WifiBackend, WifiNetwork, WifiSecurity, add_network,
};

pub const IWD_SERVICE: &str = "net.connman.iwd";

const IWD_ROOT_PATH: &str = "/net/connman/iwd";
const PASSWORD_AGENT_PATH: &str = "/org/netui/IwdPasswordAgent";
const STATION_INTERFACE: &str = "net.connman.iwd.Station";
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const EMPTY_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const SCAN_REQUEST_INTERVAL: Duration = Duration::from_secs(10);
const SCAN_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);

#[proxy(
    interface = "net.connman.iwd.Station",
    default_service = "net.connman.iwd"
)]
trait IwdStation {
    fn scan(&self) -> zbus::Result<()>;
    fn disconnect(&self) -> zbus::Result<()>;
    fn get_ordered_networks(&self) -> zbus::Result<Vec<(OwnedObjectPath, i16)>>;

    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn scanning(&self) -> zbus::Result<bool>;
}

/// Every station is also a device, at the same path.
#[proxy(
    interface = "net.connman.iwd.Device",
    default_service = "net.connman.iwd"
)]
trait IwdDevice {
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
}

#[proxy(
    interface = "net.connman.iwd.Network",
    default_service = "net.connman.iwd"
)]
trait IwdNetwork {
    fn connect(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;

    #[zbus(property, name = "Type")]
    fn network_type(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;

    /// Reading this fails if the network is not saved.
    #[zbus(property, name = "KnownNetwork")]
    fn known_network(&self) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "net.connman.iwd.KnownNetwork",
    default_service = "net.connman.iwd"
)]
trait IwdKnownNetwork {
    fn forget(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "net.connman.iwd.AgentManager",
    default_service = "net.connman.iwd"
)]
trait IwdAgentManager {
    fn register_agent(&self, path: OwnedObjectPath) -> zbus::Result<()>;
    fn unregister_agent(&self, path: OwnedObjectPath) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.DBus.Introspectable",
    default_service = "net.connman.iwd"
)]
trait Introspectable {
    fn introspect(&self) -> zbus::Result<String>;
}

struct PasswordAgent {
    password: String,
}

#[interface(name = "net.connman.iwd.Agent")]
impl PasswordAgent {
    async fn request_passphrase(&self, _network: OwnedObjectPath) -> String {
        self.password.clone()
    }
}

#[derive(Clone)]
pub struct IwdBackend {
    connection: Connection,
}

impl IwdBackend {
    pub async fn connect_system() -> Result<Self, BackendError> {
        let connection = Connection::system().await.map_err(dbus_error)?;
        Ok(Self::from_connection(connection))
    }

    pub(crate) fn from_connection(connection: Connection) -> Self {
        Self { connection }
    }

    pub fn spawn_listener(&self, sender: mpsc::Sender<BackendEvent>) -> JoinHandle<()> {
        let backend = self.clone();

        tokio::spawn(async move {
            let mut last_scan = None;

            loop {
                match backend.is_wifi_active().await {
                    Ok(true) => {}
                    Ok(false) => {
                        last_scan = None;
                        if !send_wifi_turned_off(&sender).await {
                            return;
                        }
                        tokio::time::sleep(EMPTY_REFRESH_INTERVAL).await;
                        continue;
                    }
                    Err(error) if wifi_is_off_error(&error) => {
                        last_scan = None;
                        if !send_wifi_turned_off(&sender).await {
                            return;
                        }
                        tokio::time::sleep(EMPTY_REFRESH_INTERVAL).await;
                        continue;
                    }
                    Err(error) => {
                        if sender
                            .send(BackendEvent::Error(error.to_string()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                }

                let mut scan_active = backend.is_scan_running().await.unwrap_or(false);
                let scan_due = last_scan
                    .map(|instant: Instant| instant.elapsed() >= SCAN_REQUEST_INTERVAL)
                    .unwrap_or(true);

                if !scan_active && scan_due {
                    if sender
                        .send(BackendEvent::WifiScanStateChanged(true))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    last_scan = Some(Instant::now());

                    match backend.scan().await {
                        Ok(()) => scan_active = true,
                        Err(error) if scan_in_progress(&error) => scan_active = true,
                        Err(error) if wifi_is_off_error(&error) => {
                            last_scan = None;
                            if !send_wifi_turned_off(&sender).await {
                                return;
                            }
                            tokio::time::sleep(EMPTY_REFRESH_INTERVAL).await;
                            continue;
                        }
                        Err(error) => {
                            if sender
                                .send(BackendEvent::Error(format!(
                                    "Wi-Fi scan request failed: {error}"
                                )))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }

                let refresh_interval = match backend.get_networks().await {
                    Ok(networks) => {
                        let refresh_interval = if networks.is_empty() {
                            EMPTY_REFRESH_INTERVAL
                        } else {
                            REFRESH_INTERVAL
                        };
                        if sender
                            .send(BackendEvent::WifiNetworksUpdated(networks))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        refresh_interval
                    }
                    Err(error) if wifi_is_off_error(&error) => {
                        last_scan = None;
                        if !send_wifi_turned_off(&sender).await {
                            return;
                        }
                        EMPTY_REFRESH_INTERVAL
                    }
                    Err(error) => {
                        if sender
                            .send(BackendEvent::Error(error.to_string()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        RETRY_DELAY
                    }
                };

                let scan_active = backend.is_scan_running().await.unwrap_or(scan_active);
                if sender
                    .send(BackendEvent::WifiScanStateChanged(scan_active))
                    .await
                    .is_err()
                {
                    return;
                }
                let refresh_interval = if scan_active {
                    SCAN_POLL_INTERVAL
                } else {
                    refresh_interval
                };

                match tokio::time::timeout(refresh_interval, backend.wait_for_station_change())
                    .await
                {
                    Ok(Ok(())) | Err(_) => {}
                    Ok(Err(error)) => {
                        if sender
                            .send(BackendEvent::Error(error.to_string()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                    }
                }
            }
        })
    }

    async fn station_paths(&self) -> Result<Vec<String>, BackendError> {
        let root = self.introspect(IWD_ROOT_PATH).await?;
        let mut stations = Vec::new();

        // iwd does not provide ObjectManager, so walk root -> adapter -> device.
        for adapter in child_nodes(&root) {
            let adapter_path = format!("{IWD_ROOT_PATH}/{adapter}");
            let Ok(adapter_xml) = self.introspect(&adapter_path).await else {
                continue;
            };

            if exposes_interface(&adapter_xml, STATION_INTERFACE) {
                stations.push(adapter_path);
                continue;
            }

            for device in child_nodes(&adapter_xml) {
                let device_path = format!("{adapter_path}/{device}");
                let Ok(device_xml) = self.introspect(&device_path).await else {
                    continue;
                };

                if exposes_interface(&device_xml, STATION_INTERFACE) {
                    stations.push(device_path);
                }
            }
        }

        Ok(stations)
    }

    async fn introspect(&self, path: &str) -> Result<String, BackendError> {
        IntrospectableProxy::builder(&self.connection)
            .path(path)
            .map_err(dbus_error)?
            .build()
            .await
            .map_err(dbus_error)?
            .introspect()
            .await
            .map_err(dbus_error)
    }

    async fn station_proxy<'a>(
        &'a self,
        path: &'a str,
    ) -> Result<IwdStationProxy<'a>, BackendError> {
        IwdStationProxy::builder(&self.connection)
            .path(path)
            .map_err(dbus_error)?
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn is_scan_running(&self) -> Result<bool, BackendError> {
        for station_path in self.station_paths().await? {
            if self
                .station_proxy(&station_path)
                .await?
                .scanning()
                .await
                .map_err(dbus_error)?
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    async fn is_wifi_active(&self) -> Result<bool, BackendError> {
        let station_paths = self.station_paths().await?;
        if station_paths.is_empty() {
            return Ok(false);
        }

        for path in station_paths {
            let state = self
                .station_proxy(&path)
                .await?
                .state()
                .await
                .map_err(dbus_error)?;
            if !state.eq_ignore_ascii_case("off") {
                return Ok(true);
            }
        }

        Ok(false)
    }

    async fn network_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<IwdNetworkProxy<'_>, BackendError> {
        IwdNetworkProxy::builder(&self.connection)
            .path(path)
            .map_err(dbus_error)?
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn agent_manager_proxy(&self) -> Result<IwdAgentManagerProxy<'_>, BackendError> {
        IwdAgentManagerProxy::builder(&self.connection)
            .path(IWD_ROOT_PATH)
            .map_err(dbus_error)?
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn known_network_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<IwdKnownNetworkProxy<'_>, BackendError> {
        IwdKnownNetworkProxy::builder(&self.connection)
            .path(path)
            .map_err(dbus_error)?
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn connect_network(
        &self,
        target: &WifiNetwork,
        password: String,
    ) -> Result<(), BackendError> {
        let station = self.station_proxy(&target.objects.adapter).await?;
        let listed = station.get_ordered_networks().await.map_err(dbus_error)?;
        if !listed
            .iter()
            .any(|(path, _)| *path == target.objects.network)
        {
            return Err(BackendError::Unavailable(format!(
                "Wi-Fi network {:?} is no longer available",
                target.ssid
            )));
        }

        if target.security == WifiSecurity::WpaEnterprise {
            return Err(BackendError::Unavailable(
                "enterprise Wi-Fi authentication is not implemented".into(),
            ));
        }

        let network = self.network_proxy(target.objects.network.clone()).await?;
        let agent_path = OwnedObjectPath::try_from(PASSWORD_AGENT_PATH).map_err(dbus_error)?;
        let agent_manager = self.agent_manager_proxy().await?;
        self.connection
            .object_server()
            .at(PASSWORD_AGENT_PATH, PasswordAgent { password })
            .await
            .map_err(dbus_error)?;

        if let Err(error) = agent_manager.register_agent(agent_path.clone()).await {
            let _ = self
                .connection
                .object_server()
                .remove::<PasswordAgent, _>(PASSWORD_AGENT_PATH)
                .await;
            return Err(dbus_error(error));
        }

        let connect_result = network.connect().await.map_err(dbus_error);
        let unregister_result = agent_manager
            .unregister_agent(agent_path)
            .await
            .map_err(dbus_error);
        let remove_result = self
            .connection
            .object_server()
            .remove::<PasswordAgent, _>(PASSWORD_AGENT_PATH)
            .await
            .map(|_| ())
            .map_err(dbus_error);

        connect_result?;
        unregister_result?;
        remove_result
    }

    async fn wait_for_station_change(&self) -> Result<(), BackendError> {
        let mut changes = FuturesUnordered::new();

        for path in self.station_paths().await? {
            let properties = PropertiesProxy::builder(&self.connection)
                .destination(IWD_SERVICE)
                .map_err(dbus_error)?
                .path(path)
                .map_err(dbus_error)?
                .build()
                .await
                .map_err(dbus_error)?;
            let mut changed = properties
                .receive_properties_changed()
                .await
                .map_err(dbus_error)?;

            changes.push(async move { changed.next().await });
        }

        if changes.is_empty() {
            tokio::time::sleep(RETRY_DELAY).await;
        } else {
            let _ = changes.next().await;
        }

        Ok(())
    }
}

#[async_trait]
impl WifiBackend for IwdBackend {
    async fn scan(&self) -> Result<(), BackendError> {
        let station_paths = self.station_paths().await?;
        if station_paths.is_empty() {
            return Err(BackendError::Unavailable(
                "iwd is not managing a station interface".into(),
            ));
        }

        let mut active_station = false;
        for path in station_paths {
            let station = self.station_proxy(&path).await?;
            if station
                .state()
                .await
                .map_err(dbus_error)?
                .eq_ignore_ascii_case("off")
            {
                continue;
            }
            active_station = true;
            station.scan().await.map_err(dbus_error)?;
        }

        if !active_station {
            return Err(BackendError::Unavailable(
                "iwd is not managing an active station interface".into(),
            ));
        }

        Ok(())
    }

    async fn get_networks(&self) -> Result<Vec<WifiNetwork>, BackendError> {
        let mut rows = NetworkRows::new();

        for station_path in self.station_paths().await? {
            let adapter = OwnedObjectPath::try_from(station_path).map_err(dbus_error)?;
            let Ok(station) = self.station_proxy(&adapter).await else {
                continue;
            };
            let Ok(ordered_networks) = station.get_ordered_networks().await else {
                continue;
            };
            for (path, signal) in ordered_networks {
                let Ok(network) = self.network_proxy(path.clone()).await else {
                    continue;
                };
                let Ok(ssid) = network.name().await else {
                    continue;
                };
                let Ok(network_type) = network.network_type().await else {
                    continue;
                };
                let Ok(connected) = network.connected().await else {
                    continue;
                };
                let security = iwd_security(&network_type);

                add_network(
                    &mut rows,
                    ssid.clone().into_bytes(),
                    WifiNetwork {
                        ssid,
                        signal_strength: iwd_signal_to_percentage(signal),
                        security,
                        secure: security.is_secure(),
                        connected,
                        objects: NetworkObjects {
                            adapter: adapter.clone(),
                            network: path,
                            profile: network.known_network().await.ok(),
                        },
                    },
                );
            }
        }

        Ok(rows.into_values().collect())
    }

    async fn initiate_connection(
        &self,
        network: &WifiNetwork,
        password: String,
    ) -> Result<(), BackendError> {
        self.connect_network(network, password).await
    }

    async fn disconnect_network(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        // The station may have moved to another network since the row was read.
        let connected = self
            .network_proxy(network.objects.network.clone())
            .await?
            .connected()
            .await
            .map_err(dbus_error)?;
        if !connected {
            return Err(BackendError::Unavailable(format!(
                "Wi-Fi network {:?} is not connected",
                network.ssid
            )));
        }

        self.station_proxy(&network.objects.adapter)
            .await?
            .disconnect()
            .await
            .map_err(dbus_error)
    }

    async fn forget_network(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        let profile = match &network.objects.profile {
            Some(profile) => profile.clone(),
            // iwd may have saved the network since the row was read.
            None => self
                .network_proxy(network.objects.network.clone())
                .await?
                .known_network()
                .await
                .map_err(dbus_error)?,
        };

        self.known_network_proxy(profile)
            .await?
            .forget()
            .await
            .map_err(dbus_error)
    }

    async fn interface_name(&self, network: &WifiNetwork) -> Result<String, BackendError> {
        IwdDeviceProxy::builder(&self.connection)
            .path(network.objects.adapter.clone())
            .map_err(dbus_error)?
            .build()
            .await
            .map_err(dbus_error)?
            .name()
            .await
            .map_err(dbus_error)
    }
}

fn child_nodes(xml: &str) -> Vec<&str> {
    const PREFIX: &str = "<node name=\"";

    xml.match_indices(PREFIX)
        .filter_map(|(offset, _)| {
            let remainder = &xml[offset + PREFIX.len()..];
            remainder.find('"').map(|end| &remainder[..end])
        })
        .collect()
}

fn exposes_interface(xml: &str, interface: &str) -> bool {
    xml.contains(&format!("<interface name=\"{interface}\""))
}

fn iwd_signal_to_percentage(signal: i16) -> u8 {
    let percentage = (i32::from(signal) + 10_000) * 100 / 6_000;
    percentage.clamp(0, 100) as u8
}

fn iwd_security(network_type: &str) -> WifiSecurity {
    match network_type {
        "open" => WifiSecurity::Open,
        "wep" => WifiSecurity::Wep,
        "psk" => WifiSecurity::WpaPersonal,
        "8021x" => WifiSecurity::WpaEnterprise,
        _ => WifiSecurity::Unknown,
    }
}

fn dbus_error(error: impl Display) -> BackendError {
    BackendError::Operation(error.to_string())
}

fn scan_in_progress(error: &BackendError) -> bool {
    matches!(error, BackendError::Operation(message) if message.contains("InProgress"))
}

async fn send_wifi_turned_off(sender: &mpsc::Sender<BackendEvent>) -> bool {
    sender.send(BackendEvent::WifiTurnedOff).await.is_ok()
}

fn wifi_is_off_error(error: &BackendError) -> bool {
    if error.is_service_unavailable() {
        return true;
    }

    let message = error.to_string().to_ascii_lowercase();
    [
        "iwd is not managing",
        "not managing a station",
        "no station interface",
        "no such device",
        "device not found",
        "powered off",
        "serviceunknown",
        "namehasnoowner",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::wifi_is_off_error;
    use crate::backend::BackendError;

    #[test]
    fn recognizes_non_fatal_iwd_off_states() {
        assert!(wifi_is_off_error(&BackendError::Unavailable(
            "iwd is not managing a station interface".into()
        )));
        assert!(wifi_is_off_error(&BackendError::Operation(
            "device not found".into()
        )));
        assert!(wifi_is_off_error(&BackendError::ServiceUnavailable {
            service: "net.connman.iwd".into(),
        }));
        assert!(!wifi_is_off_error(&BackendError::Operation(
            "permission denied".into()
        )));
    }
}
