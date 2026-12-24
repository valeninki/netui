use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{sync::mpsc, task::JoinHandle};
use zbus::{Connection, fdo::PropertiesProxy, interface, proxy, zvariant::OwnedObjectPath};

use crate::app::BackendEvent;

use super::{BackendError, WifiBackend, WifiNetwork, WifiSecurity};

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

    #[zbus(property, name = "KnownNetwork")]
    fn known_network(&self) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "net.connman.iwd.KnownNetwork",
    default_service = "net.connman.iwd"
)]
trait IwdKnownNetwork {
    fn forget(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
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

    async fn known_ssids(&self) -> Result<BTreeSet<String>, BackendError> {
        let root = self.introspect(IWD_ROOT_PATH).await?;
        let mut known_ssids = BTreeSet::new();

        for node in child_nodes(&root) {
            let path = format!("{IWD_ROOT_PATH}/{node}");
            let Ok(xml) = self.introspect(&path).await else {
                continue;
            };
            if !exposes_interface(&xml, "net.connman.iwd.KnownNetwork") {
                continue;
            }

            let Ok(path) = OwnedObjectPath::try_from(path) else {
                continue;
            };
            let Ok(network) = self.known_network_proxy(path).await else {
                continue;
            };
            if let Ok(ssid) = network.name().await {
                known_ssids.insert(ssid);
            }
        }

        Ok(known_ssids)
    }

    async fn connect_network(&self, ssid: String, password: String) -> Result<(), BackendError> {
        let mut target_network = None;

        for station_path in self.station_paths().await? {
            let station = self.station_proxy(&station_path).await?;
            for (path, _) in station.get_ordered_networks().await.map_err(dbus_error)? {
                let network = self.network_proxy(path.clone()).await?;
                if network.name().await.map_err(dbus_error)? == ssid {
                    target_network = Some(network);
                    break;
                }
            }

            if target_network.is_some() {
                break;
            }
        }

        let Some(network) = target_network else {
            return Err(BackendError::Unavailable(format!(
                "Wi-Fi network {ssid:?} is no longer available"
            )));
        };

        if network.network_type().await.map_err(dbus_error)? == "8021x" {
            return Err(BackendError::Unavailable(
                "enterprise Wi-Fi authentication is not implemented".into(),
            ));
        }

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

    async fn disconnect_connected_network(&self) -> Result<(), BackendError> {
        for station_path in self.station_paths().await? {
            let station = self.station_proxy(&station_path).await?;
            let state = station.state().await.map_err(dbus_error)?;
            if matches!(state.as_str(), "connected" | "connecting") {
                return station.disconnect().await.map_err(dbus_error);
            }
        }

        Err(BackendError::Unavailable(
            "iwd has no connected Wi-Fi network".into(),
        ))
    }

    async fn forget_network_profile(&self, ssid: String) -> Result<(), BackendError> {
        for station_path in self.station_paths().await? {
            let station = self.station_proxy(&station_path).await?;
            for (path, _) in station.get_ordered_networks().await.map_err(dbus_error)? {
                let network = self.network_proxy(path).await?;
                if network.name().await.map_err(dbus_error)? != ssid {
                    continue;
                }

                let known_path = network.known_network().await.map_err(dbus_error)?;
                if known_path.as_str() != "/" {
                    return self
                        .known_network_proxy(known_path)
                        .await?
                        .forget()
                        .await
                        .map_err(dbus_error);
                }
            }
        }

        let root = self.introspect(IWD_ROOT_PATH).await?;
        for node in child_nodes(&root) {
            let path = format!("{IWD_ROOT_PATH}/{node}");
            let Ok(xml) = self.introspect(&path).await else {
                continue;
            };
            if !exposes_interface(&xml, "net.connman.iwd.KnownNetwork") {
                continue;
            }

            let path = OwnedObjectPath::try_from(path).map_err(dbus_error)?;
            let network = self.known_network_proxy(path).await?;
            if network.name().await.map_err(dbus_error)? == ssid {
                return network.forget().await.map_err(dbus_error);
            }
        }

        Err(BackendError::Unavailable(format!(
            "no saved profile exists for Wi-Fi network {ssid:?}"
        )))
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
        let mut networks = BTreeMap::new();
        let known_ssids = self.known_ssids().await.unwrap_or_default();

        for station_path in self.station_paths().await? {
            let Ok(station) = self.station_proxy(&station_path).await else {
                continue;
            };
            let Ok(ordered_networks) = station.get_ordered_networks().await else {
                continue;
            };
            for (path, signal) in ordered_networks {
                let Ok(network) = self.network_proxy(path).await else {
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
                let is_known = known_ssids.contains(&ssid)
                    || matches!(network.known_network().await, Ok(path) if path.as_str() != "/");
                let wifi_network = WifiNetwork {
                    ssid,
                    signal_strength: iwd_signal_to_percentage(signal),
                    security,
                    secure: security.is_secure(),
                    connected,
                    is_known,
                };

                merge_network(&mut networks, wifi_network);
            }
        }

        Ok(networks.into_values().collect())
    }

    async fn initiate_connection(
        &self,
        ssid: String,
        password: String,
    ) -> Result<(), BackendError> {
        self.connect_network(ssid, password).await
    }

    async fn disconnect_current_network(&self) -> Result<(), BackendError> {
        self.disconnect_connected_network().await
    }

    async fn forget_network(&self, ssid: String) -> Result<(), BackendError> {
        self.forget_network_profile(ssid).await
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

fn merge_network(networks: &mut BTreeMap<String, WifiNetwork>, network: WifiNetwork) {
    networks
        .entry(network.ssid.clone())
        .and_modify(|existing| {
            existing.signal_strength = existing.signal_strength.max(network.signal_strength);
            existing.connected |= network.connected;
            existing.is_known |= network.is_known;
            if network.connected || !existing.secure {
                existing.security = network.security;
                existing.secure = network.secure;
            }
        })
        .or_insert(network);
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
    use std::collections::BTreeMap;

    use super::{merge_network, wifi_is_off_error};
    use crate::backend::{BackendError, WifiNetwork, WifiSecurity};

    fn network(ssid: &str, security: WifiSecurity, signal_strength: u8) -> WifiNetwork {
        WifiNetwork {
            ssid: ssid.into(),
            signal_strength,
            security,
            secure: security.is_secure(),
            connected: false,
            is_known: false,
        }
    }

    fn merged(found: impl IntoIterator<Item = WifiNetwork>) -> Vec<WifiNetwork> {
        let mut networks = BTreeMap::new();
        for network in found {
            merge_network(&mut networks, network);
        }
        networks.into_values().collect()
    }

    #[test]
    fn entries_with_one_name_keep_the_best_signal_and_any_flag() {
        let weak = WifiNetwork {
            connected: true,
            ..network("home", WifiSecurity::WpaPersonal, 30)
        };
        let strong = WifiNetwork {
            is_known: true,
            ..network("home", WifiSecurity::WpaPersonal, 90)
        };

        for found in [[weak.clone(), strong.clone()], [strong, weak]] {
            let [row]: [WifiNetwork; 1] = merged(found).try_into().expect("one row");
            assert_eq!(row.signal_strength, 90);
            assert!(row.connected);
            assert!(row.is_known);
        }
    }

    #[test]
    fn different_names_stay_separate() {
        let rows = merged([
            network("Home", WifiSecurity::Open, 50),
            network("home", WifiSecurity::Open, 50),
        ]);

        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn s1_open_and_secured_networks_with_one_name_become_one_secured_row() {
        let open = network("Cafe", WifiSecurity::Open, 100);
        let secured = network("Cafe", WifiSecurity::WpaPersonal, 60);

        for found in [[open.clone(), secured.clone()], [secured, open]] {
            let [row]: [WifiNetwork; 1] = merged(found).try_into().expect("one row");
            assert_eq!(row.security, WifiSecurity::WpaPersonal);
            assert!(row.secure);
            assert_eq!(row.signal_strength, 100);
        }
    }

    #[test]
    fn s1_the_label_of_a_connected_open_network_depends_on_list_order() {
        let open = WifiNetwork {
            connected: true,
            ..network("Cafe", WifiSecurity::Open, 100)
        };
        let secured = network("Cafe", WifiSecurity::WpaPersonal, 60);

        let open_first = merged([open.clone(), secured.clone()]);
        let open_last = merged([secured, open]);

        // iwd lists the connected network first, so this is the realistic order.
        assert!(open_first[0].connected);
        assert_eq!(open_first[0].security, WifiSecurity::WpaPersonal);
        assert_eq!(open_last[0].security, WifiSecurity::Open);
    }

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
