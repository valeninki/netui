//! A mock of the parts of systemd-networkd 262 that netui uses.
//!
//! `ListLinks`, `DescribeLink`, link object paths, `PropertiesChanged` and error names
//! follow systemd's `src/network/networkd-manager-bus.c`, `networkd-link-bus.c` and
//! `networkd-json.c`. The JSON holds only a subset of the keys networkd writes. When links come
//! and go follows `networkd-link.c`: nothing but `PropertiesChanged` on the link's object says so.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use serde_json::{Value, json};
use zbus::{Connection, Message, OwnedObjectPath, Variant, names::OwnedUniqueName};

use super::{
    Failure, PrivateBus,
    dns::{IFINDEX, RunningDns},
};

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

#[derive(Default)]
struct State {
    links: Vec<Link>,
    /// The error of every `DescribeLink`, whatever the link.
    failure: Option<&'static str>,
    /// How long after a call `DescribeLink` is answered. The answer is from before that.
    delay: Duration,
    /// Knows more about the link [`IFINDEX`].
    dns: Option<RunningDns>,
}

pub struct RunningNetworkd {
    state: Arc<Mutex<State>>,
    connection: Connection,
}

impl RunningNetworkd {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("mock links")
    }

    /// The connection that netui has to call.
    pub fn owner(&self) -> OwnedUniqueName {
        self.connection.unique_name().expect("a bus name").clone()
    }

    /// Ends networkd as a crash does.
    pub async fn stop(self) {
        self.connection.close().await.expect("an open connection");
    }

    pub fn fail_descriptions(&self, error: Option<&'static str>) {
        self.state().failure = error;
    }

    pub fn delay_descriptions(&self, delay: Duration) {
        self.state().delay = delay;
    }

    pub async fn plug_in(&self, link: Link) {
        let (index, operational) = (link.index, link.operational_state);
        self.state().links.push(link);
        self.announce(index, &[("OperationalState", operational)])
            .await;
    }

    pub async fn unplug(&self, index: i32) {
        self.state().links.retain(|link| link.index != index);
        self.announce(index, &[("AdministrativeState", "linger")])
            .await;
    }

    /// Change a link's states and announce it on the link object.
    pub async fn set_states(&self, index: i32, operational: &'static str, carrier: &'static str) {
        for link in self.state().links.iter_mut() {
            if link.index == index {
                link.operational_state = operational;
                link.carrier_state = carrier;
            }
        }
        let changed = [("OperationalState", operational), ("CarrierState", carrier)];
        self.announce(index, &changed).await;
    }

    async fn announce(&self, index: i32, changed: &[(&str, &str)]) {
        let values: HashMap<_, _> = changed
            .iter()
            .map(|(name, value)| (*name, Variant::from(*value)))
            .collect();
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
        let state = State {
            links,
            ..State::default()
        };
        Self::serve(bus, state).await
    }

    /// What `dns` knows about its link is part of the description. It must not run a networkd of
    /// its own.
    pub async fn start_with(
        bus: &PrivateBus,
        links: Vec<Link>,
        dns: &RunningDns,
    ) -> RunningNetworkd {
        let state = State {
            links,
            dns: Some(dns.probe()),
            ..State::default()
        };
        Self::serve(bus, state).await
    }

    async fn serve(bus: &PrivateBus, state: State) -> RunningNetworkd {
        let state = Arc::new(Mutex::new(state));
        let served = state.clone();
        let connection = bus
            .serve("org.freedesktop.network1", move |connection, call| {
                let state = served.clone();
                async move { dispatch(connection, call, &state).await }
            })
            .await;

        RunningNetworkd { state, connection }
    }
}

/// Both descriptions of a link as one. The second one counts where they differ.
fn merged(first: &str, second: &str) -> String {
    let parse = |text| serde_json::from_str::<serde_json::Map<_, _>>(text).expect("a description");
    let mut all = parse(first);
    all.extend(parse(second));
    Value::Object(all).to_string()
}

async fn dispatch(connection: Connection, call: Message, state: &Mutex<State>) -> zbus::Result<()> {
    let (links, failure, delay, dns) = {
        let state = state.lock().expect("mock links");
        let dns = state.dns.as_ref().map(RunningDns::probe);
        (state.links.clone(), state.failure, state.delay, dns)
    };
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
                .collect::<Result<_, zbus::Error>>()?;
            return connection.reply(&header, &(listed,)).await;
        }
        (MANAGER_PATH, MANAGER, "DescribeLink") => {
            tokio::time::sleep(delay).await;
            if let Some(error) = failure {
                return connection
                    .reply_error(&header, error, &"mock failure")
                    .await;
            }
            let index: i32 = call.body().deserialize()?;
            let link = links.iter().find(|l| l.index == index && !l.vanished);
            match link {
                Some(link) => {
                    let mut description = link.describe();
                    if let Some(dns) = dns.filter(|_| index == IFINDEX) {
                        description = merged(&description, &dns.description());
                    }
                    return connection.reply(&header, &description).await;
                }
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
