//! A mock of the parts of systemd-networkd 262 that netui uses.
//!
//! `ListLinks`, `DescribeLink`, link object paths, `PropertiesChanged` and error names
//! follow systemd's `src/network/networkd-manager-bus.c`, `networkd-link-bus.c` and
//! `networkd-json.c`. The JSON holds only a subset of the keys networkd writes.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use zbus::{
    Connection, Message,
    zvariant::{self, OwnedObjectPath},
};

use super::{Failure, PrivateBus};

const MANAGER_PATH: &str = "/org/freedesktop/network1";
const MANAGER: &str = "org.freedesktop.network1.Manager";

#[derive(Clone)]
pub struct Link {
    index: i32,
    name: &'static str,
    /// `ether`, `wlan`, `loopback` and so on.
    link_type: &'static str,
    /// Set for virtual devices only, for example `veth` or `bridge`.
    kind: Option<&'static str>,
    operational_state: &'static str,
    carrier_state: &'static str,
    addresses: Vec<(IpAddr, u8)>,
    /// Gone between `ListLinks` and `DescribeLink`.
    vanished: bool,
}

pub fn link(index: i32, name: &'static str, link_type: &'static str) -> Link {
    Link {
        index,
        name,
        link_type,
        kind: None,
        operational_state: "routable",
        carrier_state: "carrier",
        addresses: Vec::new(),
        vanished: false,
    }
}

impl Link {
    pub fn kind(mut self, kind: &'static str) -> Self {
        self.kind = Some(kind);
        self
    }

    pub fn states(mut self, operational: &'static str, carrier: &'static str) -> Self {
        self.operational_state = operational;
        self.carrier_state = carrier;
        self
    }

    pub fn address(mut self, address: &str, prefix: u8) -> Self {
        self.addresses
            .push((address.parse().expect("test address"), prefix));
        self
    }

    pub fn vanished(mut self) -> Self {
        self.vanished = true;
        self
    }

    fn describe(&self) -> String {
        let addresses: Vec<Value> = self
            .addresses
            .iter()
            .map(|(address, prefix)| {
                let (family, bytes) = match address {
                    IpAddr::V4(v4) => (2, v4.octets().to_vec()),
                    IpAddr::V6(v6) => (10, v6.octets().to_vec()),
                };
                json!({
                    "Family": family,
                    "Address": bytes,
                    "AddressString": address.to_string(),
                    "PrefixLength": prefix,
                })
            })
            .collect();

        let mut description = json!({
            "Index": self.index,
            "Name": self.name,
            "Type": self.link_type,
            "OperationalState": self.operational_state,
            "CarrierState": self.carrier_state,
        });
        if let Some(kind) = self.kind {
            description["Kind"] = kind.into();
        }
        // networkd leaves the key out when a link has no address.
        if !addresses.is_empty() {
            description["Addresses"] = addresses.into();
        }
        description.to_string()
    }
}

/// `sd_bus_path_encode` of the interface index: a leading digit is escaped.
fn link_path(index: i32) -> String {
    let digits = index.to_string();
    format!(
        "{MANAGER_PATH}/link/_{:02x}{}",
        digits.as_bytes()[0],
        &digits[1..]
    )
}

pub struct RunningNetworkd {
    links: Arc<Mutex<Vec<Link>>>,
    connection: Connection,
}

impl RunningNetworkd {
    /// Change a link's states and announce it on the link object.
    pub async fn set_states(&self, index: i32, operational: &'static str, carrier: &'static str) {
        for link in self.links.lock().expect("mock links").iter_mut() {
            if link.index == index {
                link.operational_state = operational;
                link.carrier_state = carrier;
            }
        }
        let values = HashMap::from([
            ("OperationalState", zvariant::Value::from(operational)),
            ("CarrierState", zvariant::Value::from(carrier)),
        ]);
        self.connection
            .emit_signal(
                None::<&str>,
                link_path(index),
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &("org.freedesktop.network1.Link", values, Vec::<&str>::new()),
            )
            .await
            .expect("signal");
    }
}

pub struct MockNetworkd;

impl MockNetworkd {
    pub async fn start(bus: &PrivateBus, links: Vec<Link>) -> RunningNetworkd {
        let links = Arc::new(Mutex::new(links));
        let served = links.clone();
        let connection = bus
            .serve("org.freedesktop.network1", move |connection, call| {
                let links = served.clone();
                async move {
                    let links = links.lock().expect("mock links").clone();
                    dispatch(connection, call, links).await
                }
            })
            .await;

        RunningNetworkd { links, connection }
    }
}

async fn dispatch(connection: Connection, call: Message, links: Vec<Link>) -> zbus::Result<()> {
    let header = call.header();
    let path = header.path().map(|p| p.as_str()).unwrap_or_default();
    let interface = header.interface().map(|i| i.as_str()).unwrap_or_default();
    let member = header.member().map(|m| m.as_str()).unwrap_or_default();

    let failure = match (path, interface, member) {
        (MANAGER_PATH, MANAGER, "ListLinks") => {
            let listed: Vec<(i32, String, OwnedObjectPath)> = links
                .iter()
                .map(|link| {
                    let path = OwnedObjectPath::try_from(link_path(link.index))?;
                    Ok((link.index, link.name.to_owned(), path))
                })
                .collect::<Result<_, zvariant::Error>>()?;
            return connection.reply(&header, &(listed,)).await;
        }
        (MANAGER_PATH, MANAGER, "DescribeLink") => {
            let index: i32 = call.body().deserialize()?;
            let link = links.iter().find(|l| l.index == index && !l.vanished);
            match link {
                Some(link) => return connection.reply(&header, &link.describe()).await,
                None if index <= 0 => Failure(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "Invalid interface index".into(),
                ),
                // networkd reuses resolved's error name for this.
                None => Failure(
                    "org.freedesktop.resolve1.NoSuchLink",
                    format!("Link {index} not known"),
                ),
            }
        }
        _ => Failure(
            "org.freedesktop.DBus.Error.UnknownMethod",
            "Unknown method".into(),
        ),
    };

    connection.reply_error(&header, failure.0, &failure.1).await
}
