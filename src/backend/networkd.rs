use std::{
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{FutureExt, StreamExt};
use netui_helper::bus_error;
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use zbus::{
    Connection, OwnedObjectPath,
    fdo::{DBusProxy, NameOwnerChangedStream},
    names::{BusName, OwnedUniqueName, WellKnownName},
    proxy,
};

use super::{
    BackendError, NetworkdManager,
    bus::{BUS, Bus, within},
    call_error, dbus_service_error, send_failure,
    signals::{Changes, name_owner, note_changes, signals_from, subscribe},
};
use crate::{
    event::{BackendEvent, Source},
    model::{NetworkInterface, OperationalState},
};

pub const NETWORKD: &str = "systemd-networkd";

const NETWORKD_SERVICE: &str = "org.freedesktop.network1";
/// One object per link.
const LINKS_PATH: &str = "/org/freedesktop/network1/link";
/// networkd uses the name that resolved has given this error.
const NO_SUCH_LINK: &str = "org.freedesktop.resolve1.NoSuchLink";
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
    /// The DNS servers that someone has set at run time, for example with `resolvectl dns`. That
    /// list outranks every file. `None` if there is none, and also if networkd does not say where
    /// its servers come from (`ConfigSource`), or if the list is empty, which it leaves out.
    pub runtime_dns_servers: Option<Vec<IpAddr>>,
    /// The DNS-over-TLS mode that someone has set at run time, for example with `resolvectl
    /// dnsovertls`, as networkd names it. `None` in the same cases.
    pub runtime_dns_over_tls: Option<String>,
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
        // `DNS` and `DNSSettings` say for each entry where it comes from, and "runtime" is what
        // was set over D-Bus. See `dns_append_json` and `dns_misc_append_json` in systemd.
        let at_runtime = |key: &str| {
            let all = description.get(key).and_then(serde_json::Value::as_array);
            let is_runtime = |item: &&serde_json::Value| {
                text(item, "ConfigSource").as_deref() == Some("runtime")
            };
            all.into_iter().flatten().filter(is_runtime)
        };
        let runtime_dns_servers: Vec<IpAddr> = at_runtime("DNS")
            .filter_map(|item| text(item, "AddressString")?.parse().ok())
            .collect();
        let runtime_dns_over_tls =
            at_runtime("DNSSettings").find_map(|item| text(item, "DNSOverTLS"));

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
            runtime_dns_servers: Some(runtime_dns_servers).filter(|servers| !servers.is_empty()),
            runtime_dns_over_tls,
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

/// Keeps the list of links up to date until netui quits. Every attempt opens its own connection to
/// the bus, so that one that was lost is replaced.
///
/// No call here can start networkd: the bus is only asked who owns its name, and everything else
/// goes to that owner.
pub fn spawn_listener(bus: Bus, sender: mpsc::Sender<BackendEvent>) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Err(error) = follow_networkd(&bus, &sender).await {
            if !send_failure(&sender, Source::Networkd, error.to_string()).await {
                return;
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    })
}

/// Listens to networkd whenever it is running. Fails if the bus does, and otherwise returns only
/// if netui quits.
async fn follow_networkd(
    bus: &Bus,
    sender: &mpsc::Sender<BackendEvent>,
) -> Result<(), BackendError> {
    let limit = bus.timeouts.call;
    let connection = &bus.connect(limit).await?;
    let failed = |error| call_error(BUS, error);
    let dbus = DBusProxy::new(connection).await.map_err(failed)?;
    let name = WellKnownName::from_static_str_unchecked(NETWORKD_SERVICE);
    // Before asking for the owner, so that no change can come in between.
    let mut changes = within(BUS, limit, async {
        dbus.receive_name_owner_changed_with_args(&[(0, name.as_str())])
            .await
            .map_err(failed)
    })
    .await?;
    let mut owner = name_owner(&dbus, name, limit).await?;

    loop {
        let next = next_owner(&mut changes, &owner);
        owner = match owner.clone() {
            Some(owner) => {
                let networkd = NetworkdDbus::new(connection.clone(), owner);
                tokio::select! {
                    // First, because a service that goes also fails the calls that wait for it.
                    biased;
                    next = next => next?,
                    () = networkd.listen(sender) => return Ok(()),
                }
            }
            None => {
                let error = format!("{NETWORKD} is not running");
                if !send_failure(sender, Source::Networkd, error).await {
                    return Ok(());
                }
                next.await?
            }
        };
    }
}

/// Waits until networkd has another connection than `current`, or none.
async fn next_owner(
    changes: &mut NameOwnerChangedStream,
    current: &Option<OwnedUniqueName>,
) -> Result<Option<OwnedUniqueName>, BackendError> {
    while let Some(change) = changes.next().await {
        let change = change.args().map_err(|error| call_error(BUS, error))?;
        let next = change.new_owner().as_ref();
        let next = next.map(|owner| OwnedUniqueName::from(owner.to_owned()));
        if next != *current {
            return Ok(next);
        }
    }
    Err(BackendError::Operation(format!(
        "the connection to {BUS} was lost"
    )))
}

/// The networkd that owns the connection `service`. Calls fail once it has stopped, also if
/// another one runs by then.
pub struct NetworkdDbus {
    connection: Connection,
    service: BusName<'static>,
}

impl NetworkdDbus {
    pub(crate) fn new(connection: Connection, owner: OwnedUniqueName) -> Self {
        Self {
            connection,
            service: owner.into_inner().into(),
        }
    }

    /// Returns only if netui quits.
    async fn listen(&self, sender: &mpsc::Sender<BackendEvent>) {
        // Before the first read, so that no change can come in between.
        let changes = loop {
            match self.changes().await {
                Ok(changes) => break changes,
                Err(error) => {
                    if !send_failure(sender, Source::Networkd, error.to_string()).await {
                        return;
                    }
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            }
        };
        let changed = Notify::new();
        tokio::select! {
            () = note_changes(changes, &changed) => {}
            () = self.refresh(sender, &changed) => {}
        }
    }

    /// Reads the links again and again. Returns only if netui quits.
    async fn refresh(&self, sender: &mpsc::Sender<BackendEvent>, changed: &Notify) {
        loop {
            // What has changed until now is about to be read.
            let _ = changed.notified().now_or_never();

            match self.get_interfaces().await {
                Ok(interfaces) => {
                    let event = BackendEvent::InterfacesUpdated(interfaces);
                    if sender.send(event).await.is_err() {
                        return;
                    }
                    // networkd does not announce everything, for example a second address.
                    let _ = tokio::time::timeout(LINK_REFRESH_INTERVAL, changed.notified()).await;
                }
                Err(error) => {
                    if !send_failure(sender, Source::Networkd, error.to_string()).await {
                        return;
                    }
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            }
        }
    }

    /// Covers every link from the moment that this returns, also one that comes later: networkd
    /// has no signal for a new or removed link, but both change the properties of its object.
    async fn changes(&self) -> Result<Changes, BackendError> {
        let rule = signals_from(&self.service)
            .path_namespace(LINKS_PATH)
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .build();
        subscribe(&self.connection, [rule], |_| true)
            .await
            .map_err(dbus_error)
    }
}

#[async_trait]
impl NetworkdManager for NetworkdDbus {
    async fn get_interfaces(&self) -> Result<Vec<NetworkInterface>, BackendError> {
        let manager = Network1ManagerProxy::builder(&self.connection)
            .destination(&self.service)
            .build()
            .await
            .map_err(dbus_error)?;
        let links = manager.list_links().await.map_err(dbus_error)?;
        let mut interfaces = Vec::with_capacity(links.len());

        for (ifindex, name, _) in links {
            let description = match manager.describe_link(ifindex).await {
                Ok(description) => description,
                // It has gone since it was listed.
                Err(error) if bus_error::is(&error, NO_SUCH_LINK) => continue,
                Err(error) => return Err(dbus_error(error)),
            };
            interfaces.push(parse_interface(name, &description)?);
        }

        Ok(interfaces)
    }
}

fn parse_interface(name: String, description: &str) -> Result<NetworkInterface, BackendError> {
    let description: serde_json::Value = serde_json::from_str(description).map_err(json_error)?;
    let text = |key: &str| description.get(key).and_then(serde_json::Value::as_str);
    let link_type = text("Type").unwrap_or_default();
    let ip_addresses = description
        .get("Addresses")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|address| address.get("AddressString"))
        .filter_map(serde_json::Value::as_str)
        .filter_map(|address| address.parse::<IpAddr>().ok())
        .collect();

    Ok(NetworkInterface {
        operational_state: parse_operational_state(text("OperationalState").unwrap_or_default()),
        carrier: matches!(
            text("CarrierState"),
            Some("carrier" | "degraded-carrier" | "enslaved")
        ),
        ip_addresses,
        // networkd has a `Kind` for virtual links only. That of a veth or tap is all that tells
        // it from a port.
        is_wired: link_type == "ether" && text("Kind").is_none(),
        is_wireless: link_type == "wlan",
        is_loopback: name == "lo" || link_type == "loopback",
        name,
    })
}

fn parse_operational_state(state: &str) -> OperationalState {
    match state {
        "missing" => OperationalState::Missing,
        "off" => OperationalState::Off,
        "no-carrier" => OperationalState::NoCarrier,
        "dormant" => OperationalState::Dormant,
        "degraded-carrier" => OperationalState::DegradedCarrier,
        "carrier" => OperationalState::Carrier,
        "degraded" => OperationalState::Degraded,
        "enslaved" => OperationalState::Enslaved,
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
    use std::net::Ipv4Addr;

    use proptest::{collection::vec, prelude::*};
    use serde_json::{Value, json};

    use super::{LinkSetup, parse_interface};
    use crate::strategies::{config, edited, ip, text};

    /// What networkd says about the state of an address or a route, and whether it is in use.
    const STATES: &[(&str, bool)] = &[
        ("configured", true),
        ("configured,marked", true),
        ("requesting,configured", true),
        ("configuring", false),
        ("requesting", false),
        ("configured,removing", false),
        ("removing", false),
        ("", false),
    ];

    /// Any JSON, often with a key that netui looks for.
    fn any_json() -> impl Strategy<Value = Value> {
        const KEYS: &[&str] = &[
            "Addresses",
            "Routes",
            "DNS",
            "DNSSettings",
            "ConfigState",
            "ConfigSource",
            "AddressString",
            "PrefixLength",
            "GatewayString",
            "DestinationPrefixLength",
            "DNSOverTLS",
            "NetworkFile",
            "SSID",
            "Type",
            "Kind",
            "OperationalState",
            "CarrierState",
        ];
        const WORDS: &[&str] = &["configured", "runtime", "192.0.2.1", "::1", "wlan", "yes"];
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            (0..=40_u8).prop_map(Value::from),
            text(6).prop_map(Value::from),
            prop::sample::select(WORDS).prop_map(Value::from),
        ];
        leaf.prop_recursive(4, 40, 6, |inner| {
            prop_oneof![
                vec(inner.clone(), 0..=4).prop_map(Value::from),
                prop::collection::btree_map(prop::sample::select(KEYS), inner, 0..=6)
                    .prop_map(|map| map.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()),
            ]
        })
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn only_what_is_in_use_counts(
            addresses in vec((ip(), 0..=32_u8, prop::sample::select(STATES)), 0..=5),
            routes in vec((ip(), 0..=1_u8, prop::sample::select(STATES)), 0..=5),
            servers in vec((ip(), any::<bool>()), 0..=4),
        ) {
            let description = json!({
                "Addresses": addresses.iter().map(|(ip, prefix, (state, _))| json!({
                    "AddressString": ip.to_string(), "PrefixLength": prefix, "ConfigState": state,
                })).collect::<Vec<_>>(),
                "Routes": routes.iter().map(|(ip, prefix, (state, _))| json!({
                    "GatewayString": ip.to_string(), "DestinationPrefixLength": prefix,
                    "ConfigState": state,
                })).collect::<Vec<_>>(),
                "DNS": servers.iter().map(|(ip, is_runtime)| json!({
                    "AddressString": ip.to_string(),
                    "ConfigSource": if *is_runtime { "runtime" } else { "static" },
                })).collect::<Vec<_>>(),
            });

            let setup = LinkSetup::parse(&description.to_string()).unwrap();

            let in_use: Vec<_> = addresses.iter()
                .filter(|(_, _, (_, is_in_use))| *is_in_use)
                .map(|(ip, prefix, _)| (*ip, *prefix)).collect();
            prop_assert_eq!(setup.addresses, in_use);
            let gateways: Vec<Ipv4Addr> = routes.iter()
                .filter(|(_, prefix, (_, is_in_use))| *is_in_use && *prefix == 0)
                .map(|(ip, ..)| *ip).collect();
            prop_assert_eq!(setup.gateways, gateways);
            let at_runtime: Vec<std::net::IpAddr> = servers.iter()
                .filter(|(_, is_runtime)| *is_runtime)
                .map(|(ip, _)| (*ip).into()).collect();
            prop_assert_eq!(setup.runtime_dns_servers.unwrap_or_default(), at_runtime);
        }

        #[test]
        fn any_description_can_be_read(
            description in prop_oneof![
                text(40),
                any_json().prop_map(|json| json.to_string()),
                any_json().prop_flat_map(|json| edited(json.to_string())),
            ],
        ) {
            let _ = LinkSetup::parse(&description);
            let _ = parse_interface("wlan0".into(), &description);
        }
    }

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
                runtime_dns_servers: None,
                runtime_dns_over_tls: None,
            }
        );
        assert_eq!(
            LinkSetup::parse(r#"{"Name": "wlan0"}"#).expect("a description"),
            LinkSetup::default()
        );
    }

    /// Shortened from what networkd 262 says after `resolvectl dns` and `resolvectl dnsovertls`:
    /// several servers, also an IPv6 one. It never mixes sources in `DNS`, which is no reason to
    /// count on that.
    #[test]
    fn what_was_set_at_run_time_is_told_from_what_a_file_sets() {
        let setup = LinkSetup::parse(
            r#"{
                "Name": "wlan0",
                "DNS": [
                    {"Family": 2, "AddressString": "10.0.0.53", "ConfigSource": "runtime"},
                    {"Family": 10, "AddressString": "2620:fe::fe", "ConfigSource": "runtime"},
                    {"Family": 2, "AddressString": "9.9.9.9", "ConfigSource": "static"}
                ],
                "DNSSettings": [
                    {"LLMNR": "yes", "ConfigSource": "runtime"},
                    {"DNSOverTLS": "opportunistic", "ConfigSource": "runtime"}
                ]
            }"#,
        )
        .expect("a description");

        assert_eq!(
            setup.runtime_dns_servers,
            Some(vec![
                "10.0.0.53".parse().unwrap(),
                "2620:fe::fe".parse().unwrap()
            ])
        );
        assert_eq!(setup.runtime_dns_over_tls.as_deref(), Some("opportunistic"));

        let from_files = LinkSetup::parse(
            r#"{
                "DNS": [{"Family": 2, "AddressString": "9.9.9.9", "ConfigSource": "static"},
                        {"Family": 2, "AddressString": "192.0.2.1", "ConfigSource": "DHCPv4"}],
                "DNSSettings": [{"DNSOverTLS": "yes", "ConfigSource": "static"}]
            }"#,
        )
        .expect("a description");
        assert_eq!(from_files.runtime_dns_servers, None);
        assert_eq!(from_files.runtime_dns_over_tls, None);
    }

    /// Older networkd versions do not say where a setting comes from.
    #[test]
    fn without_a_source_nothing_counts_as_set_at_run_time() {
        let setup = LinkSetup::parse(
            r#"{
                "DNS": [{"Family": 2, "AddressString": "10.0.0.53"}],
                "DNSSettings": [{"DNSOverTLS": "no"}]
            }"#,
        )
        .expect("a description");

        assert_eq!(setup.runtime_dns_servers, None);
        assert_eq!(setup.runtime_dns_over_tls, None);
    }
}
