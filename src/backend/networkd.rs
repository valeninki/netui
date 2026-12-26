use std::{
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{sync::mpsc, task::JoinHandle};
use zbus::{Connection, fdo::PropertiesProxy, proxy, zvariant::OwnedObjectPath};

use crate::app::{BackendEvent, Source};

use super::{
    BackendError, NetworkInterface, NetworkdManager, OperationalState,
    bus::{Bus, within},
    call_error, dbus_service_error, send_failure,
};

pub(super) const NETWORKD: &str = "systemd-networkd";

const NETWORKD_SERVICE: &str = "org.freedesktop.network1";
const NETWORKD_MANAGER_PATH: &str = "/org/freedesktop/network1";
const LINK_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[proxy(
    interface = "org.freedesktop.network1.Manager",
    default_service = "org.freedesktop.network1",
    default_path = "/org/freedesktop/network1"
)]
trait Network1Manager {
    fn list_links(&self) -> zbus::Result<Vec<(i32, String, OwnedObjectPath)>>;
    fn describe_link(&self, ifindex: i32) -> zbus::Result<String>;
    #[zbus(name = "DescribeLink", no_autostart)]
    fn describe_link_if_running(&self, ifindex: i32) -> zbus::Result<String>;
}

/// How networkd has set up a link, as far as a profile can change that.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LinkSetup {
    /// The `.network` file that the link uses. `None` if networkd does not manage the link.
    pub file: Option<PathBuf>,
    /// The Wi-Fi network that networkd has chosen the file for.
    pub ssid: Option<String>,
    /// With the prefix. Only those that are in use.
    pub addresses: Vec<(Ipv4Addr, u8)>,
    /// The gateways of the default routes that are in use.
    pub gateways: Vec<Ipv4Addr>,
}

impl LinkSetup {
    fn parse(description: &str) -> Result<Self, BackendError> {
        let description: serde_json::Value =
            serde_json::from_str(description).map_err(json_error)?;
        let text = |value: &serde_json::Value, key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        let ip = |value: &serde_json::Value, key: &str| text(value, key)?.parse().ok();
        // networkd also lists what it still has to set, and what it is removing.
        let in_use = |key: &str| {
            let all = description.get(key).and_then(serde_json::Value::as_array);
            all.into_iter().flatten().filter(|item| {
                let state = text(item, "ConfigState").unwrap_or_default();
                let mut states = state.split(',');
                states.clone().any(|state| state == "configured")
                    && !states.any(|state| state == "removing")
            })
        };
        let prefix = |value: &serde_json::Value, key: &str| {
            let prefix = value.get(key)?.as_u64()?;
            u8::try_from(prefix).ok()
        };

        Ok(Self {
            file: text(&description, "NetworkFile").map(Into::into),
            ssid: text(&description, "SSID"),
            addresses: in_use("Addresses")
                .filter_map(|item| {
                    Some((ip(item, "AddressString")?, prefix(item, "PrefixLength")?))
                })
                .collect(),
            gateways: in_use("Routes")
                .filter(|item| prefix(item, "DestinationPrefixLength") == Some(0))
                .filter_map(|item| ip(item, "GatewayString"))
                .collect(),
        })
    }
}

/// Reads the [`LinkSetup`] of one link.
pub struct LinkReader {
    manager: Network1ManagerProxy<'static>,
    ifindex: i32,
    call_timeout: Duration,
}

impl LinkReader {
    pub async fn open(bus: &Bus, interface: &str) -> Result<Self, BackendError> {
        let connection = bus.connect(bus.timeouts.call).await?;
        Ok(Self {
            manager: Network1ManagerProxy::new(&connection)
                .await
                .map_err(dbus_error)?,
            ifindex: bus.ifindex(interface).await?,
            call_timeout: bus.timeouts.call,
        })
    }

    /// Fails with [`BackendError::ServiceUnavailable`] if networkd is not running.
    pub async fn read(&self) -> Result<LinkSetup, BackendError> {
        let description = within(NETWORKD, self.call_timeout, async {
            let description = self.manager.describe_link_if_running(self.ifindex).await;
            description.map_err(|error| dbus_service_error(NETWORKD, error))
        });
        LinkSetup::parse(&description.await?)
    }

    /// Whether networkd manages the link once it is connected to `ssid`. If only files for
    /// certain networks match it, networkd takes it over at that point, which can take until
    /// `patience` is over.
    pub async fn is_managed_on(
        &self,
        ssid: &str,
        patience: Duration,
    ) -> Result<bool, BackendError> {
        let started = Instant::now();
        loop {
            match self.read().await {
                Ok(setup) if setup.file.is_some() && setup.ssid.as_deref() == Some(ssid) => {
                    return Ok(true);
                }
                Ok(_) => {}
                Err(error) if error.is_service_unavailable() => return Ok(false),
                Err(error) => return Err(error),
            }
            if started.elapsed() >= patience {
                return Ok(false);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[derive(Clone)]
pub struct NetworkdDbus {
    connection: Connection,
}

impl NetworkdDbus {
    pub(crate) fn from_connection(connection: Connection) -> Self {
        Self { connection }
    }

    pub fn spawn_listener(&self, sender: mpsc::Sender<BackendEvent>) -> JoinHandle<()> {
        let manager = self.clone();

        tokio::spawn(async move {
            loop {
                match manager.get_interfaces().await {
                    Ok(interfaces) => {
                        if sender
                            .send(BackendEvent::InterfacesUpdated(interfaces))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        let unanswered = error.is_timeout();
                        if !send_failure(&sender, Source::Networkd, error.to_string()).await {
                            return;
                        }
                        // It may only be slow. Waiting for a link to change could take the
                        // whole refresh interval.
                        if unanswered {
                            tokio::time::sleep(RETRY_DELAY).await;
                            continue;
                        }
                    }
                }

                match tokio::time::timeout(LINK_REFRESH_INTERVAL, manager.wait_for_link_change())
                    .await
                {
                    Ok(Ok(())) | Err(_) => {}
                    Ok(Err(error)) => {
                        if !send_failure(&sender, Source::Networkd, error.to_string()).await {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                    }
                }
            }
        })
    }

    async fn manager_proxy(&self) -> Result<Network1ManagerProxy<'_>, BackendError> {
        Network1ManagerProxy::builder(&self.connection)
            .destination(NETWORKD_SERVICE)
            .map_err(dbus_error)?
            .path(NETWORKD_MANAGER_PATH)
            .map_err(dbus_error)?
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn wait_for_link_change(&self) -> Result<(), BackendError> {
        let links = self
            .manager_proxy()
            .await?
            .list_links()
            .await
            .map_err(dbus_error)?;
        let mut changes = FuturesUnordered::new();

        for (_, _, path) in links {
            let properties = PropertiesProxy::builder(&self.connection)
                .destination(NETWORKD_SERVICE)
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
impl NetworkdManager for NetworkdDbus {
    async fn get_interfaces(&self) -> Result<Vec<NetworkInterface>, BackendError> {
        let manager = self.manager_proxy().await?;
        let links = manager.list_links().await.map_err(dbus_error)?;
        let mut interfaces = Vec::with_capacity(links.len());

        for (ifindex, name, _) in links {
            let description = manager.describe_link(ifindex).await.map_err(dbus_error)?;
            let description: serde_json::Value =
                serde_json::from_str(&description).map_err(json_error)?;
            let operational_state = description
                .get("OperationalState")
                .and_then(serde_json::Value::as_str)
                .map(parse_operational_state)
                .unwrap_or(OperationalState::Unknown);
            let carrier = description
                .get("CarrierState")
                .and_then(serde_json::Value::as_str)
                == Some("carrier");
            let link_type = description
                .get("Type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let is_loopback = name == "lo" || link_type == "loopback";
            let ip_addresses = description
                .get("Addresses")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|address| address.get("AddressString"))
                .filter_map(serde_json::Value::as_str)
                .filter_map(|address| address.parse::<IpAddr>().ok())
                .collect();

            interfaces.push(NetworkInterface {
                name,
                operational_state,
                carrier,
                ip_addresses,
                is_wired: link_type == "ether",
                is_wireless: link_type == "wlan",
                is_loopback,
            });
        }

        Ok(interfaces)
    }
}

fn parse_operational_state(state: &str) -> OperationalState {
    match state {
        "off" => OperationalState::Off,
        "no-carrier" => OperationalState::NoCarrier,
        "dormant" => OperationalState::Dormant,
        "degraded" => OperationalState::Degraded,
        "routable" => OperationalState::Routable,
        _ => OperationalState::Unknown,
    }
}

fn dbus_error(error: zbus::Error) -> BackendError {
    call_error(NETWORKD, error)
}

fn json_error(error: serde_json::Error) -> BackendError {
    BackendError::Operation(format!("invalid networkd link description: {error}"))
}

#[cfg(test)]
mod tests {
    use super::LinkSetup;

    /// Shortened from what networkd 262 says about a link with a profile of netui's.
    #[test]
    fn a_link_is_described_by_what_is_in_use() {
        let setup = LinkSetup::parse(
            r#"{
                "Name": "wlan0", "SSID": "home", "AdministrativeState": "configured",
                "NetworkFile": "/run/systemd/network/00-netui-wifi-686f6d65-wlan0.network",
                "Addresses": [
                    {"Family": 10, "AddressString": "fe80::1", "PrefixLength": 64,
                     "ConfigState": "configured"},
                    {"Family": 2, "AddressString": "192.0.2.10", "PrefixLength": 24,
                     "ConfigState": "configured"},
                    {"Family": 2, "AddressString": "192.0.2.11", "PrefixLength": 24,
                     "ConfigState": "configuring"},
                    {"Family": 2, "AddressString": "192.0.2.12", "PrefixLength": 24,
                     "ConfigState": "configured,removing"}
                ],
                "Routes": [
                    {"Family": 2, "DestinationString": "192.0.2.0", "DestinationPrefixLength": 24,
                     "ConfigState": "configured"},
                    {"Family": 2, "DestinationString": "0.0.0.0", "DestinationPrefixLength": 0,
                     "GatewayString": "192.0.2.1", "ConfigState": "configured"},
                    {"Family": 2, "DestinationString": "0.0.0.0", "DestinationPrefixLength": 0,
                     "GatewayString": "192.0.2.2", "ConfigState": "requesting"},
                    {"Family": 2, "DestinationString": "198.51.100.0",
                     "DestinationPrefixLength": 24, "GatewayString": "192.0.2.3",
                     "ConfigState": "configured"}
                ]
            }"#,
        )
        .expect("a description");

        assert_eq!(
            setup,
            LinkSetup {
                file: Some("/run/systemd/network/00-netui-wifi-686f6d65-wlan0.network".into()),
                ssid: Some("home".into()),
                addresses: vec![([192, 0, 2, 10].into(), 24)],
                gateways: vec![[192, 0, 2, 1].into()],
            }
        );
        assert_eq!(
            LinkSetup::parse(r#"{"Name": "wlan0"}"#).expect("a description"),
            LinkSetup::default()
        );
    }
}
