//! A mock of the parts of iwd 3.12 that netui uses.
//!
//! Interfaces, signatures, object paths and error names follow iwd's `src/` (`station.c`,
//! `network.c`, `knownnetworks.c`, `agent.c`, `dbus.c`). Replies that come from the D-Bus
//! layer (introspection, properties, `GetManagedObjects`, unknown methods) follow ell 0.83
//! `ell/dbus-service.c`, the library iwd is built on.
//!
//! Left out because netui never touches it: BSS objects, `StationDiagnostic`, the `Adapter`
//! members, and those of `Device` except `Name`.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use netui_helper::bus_error;
use tokio::sync::Notify;
use zbus::{
    Connection, Message, ObjectPath, OwnedObjectPath, Variant, message::Header,
    names::OwnedUniqueName,
};

use super::{Failure, PrivateBus};

const ROOT: &str = "/net/connman/iwd";
const DAEMON: &str = "net.connman.iwd.Daemon";
const DEVICE: &str = "net.connman.iwd.Device";
const STATION: &str = "net.connman.iwd.Station";
const NETWORK: &str = "net.connman.iwd.Network";
const KNOWN_NETWORK: &str = "net.connman.iwd.KnownNetwork";
const AGENT_MANAGER: &str = "net.connman.iwd.AgentManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

/// A network an access point offers to one station.
#[derive(Clone)]
pub struct Network {
    ssid: &'static str,
    /// `open`, `wep`, `psk` or `8021x`.
    kind: &'static str,
    /// Hundredths of a dBm, as `GetOrderedNetworks` reports it.
    signal: i16,
    /// What the access point accepts.
    passphrase: &'static str,
    /// The passphrase in iwd's saved profile, if there is one.
    saved: Option<&'static str>,
    connected: bool,
}

pub fn network(ssid: &'static str, kind: &'static str, signal: i16) -> Network {
    Network {
        ssid,
        kind,
        signal,
        passphrase: "correct horse",
        saved: None,
        connected: false,
    }
}

impl Network {
    pub fn known(mut self) -> Self {
        self.saved = Some(self.passphrase);
        self
    }

    /// A saved profile whose passphrase the access point no longer accepts. An empty one is
    /// missing from an 802.1X profile, so iwd asks for it.
    pub fn saved_with(mut self, passphrase: &'static str) -> Self {
        self.saved = Some(passphrase);
        self
    }

    pub fn connected(mut self) -> Self {
        self.connected = true;
        self.known()
    }
}

/// A station and the networks it can see. Station `n` is at `/net/connman/iwd/0/<n>`.
pub struct Station {
    index: u32,
    /// The kernel's name for the adapter.
    name: String,
    state: &'static str,
    scanning: bool,
    networks: Vec<Network>,
}

pub fn station(index: u32, networks: Vec<Network>) -> Station {
    let state = if networks.iter().any(|network| network.connected) {
        "connected"
    } else {
        "disconnected"
    };

    Station {
        index,
        name: format!("wlan{index}"),
        state,
        scanning: false,
        networks,
    }
}

impl Station {
    pub fn state(mut self, state: &'static str) -> Self {
        self.state = state;
        self
    }

    fn path(&self) -> String {
        station_path(self.index)
    }
}

pub fn station_path(index: u32) -> String {
    format!("{ROOT}/0/{index}")
}

fn hex(ssid: &str) -> String {
    ssid.bytes().map(|byte| format!("{byte:02x}")).collect()
}

pub fn network_path(station: u32, ssid: &str, kind: &str) -> String {
    format!("{}/{}_{kind}", station_path(station), hex(ssid))
}

pub fn known_path(ssid: &str, kind: &str) -> String {
    format!("{ROOT}/{}_{kind}", hex(ssid))
}

/// A saved profile. It exists whether or not the network is in range.
struct Known {
    ssid: &'static str,
    kind: &'static str,
    passphrase: &'static str,
}

/// How long the parts of a connection take that are not D-Bus.
#[derive(Clone, Copy, Default)]
pub struct Radio {
    /// Leaving the previous network. iwd refuses `Disconnect` meanwhile.
    pub leaving: Duration,
    pub joining: Duration,
    /// Spend `joining` on DHCP. When that is interrupted, iwd 3.12 forgets to answer
    /// `Connect`: only `station_connect_cb` does it, and by then it has run already.
    pub joining_is_dhcp: bool,
}

#[derive(Default)]
struct State {
    stations: Vec<Station>,
    known: Vec<Known>,
    /// Registered agents, oldest first: the owner's unique name and the agent path.
    agents: Vec<(String, OwnedObjectPath)>,
    /// Networks whose passphrase failed. iwd asks for the next one, but only once: it forgets
    /// this as soon as it asks, whatever comes of it (`network_connect_psk`).
    ask_again: BTreeSet<String>,
    /// Every call that changes something, in order.
    calls: Vec<String>,
    /// How many calls have arrived, of any kind, answered or not.
    received: usize,
    /// Each passphrase an agent returned, with the network it was asked for.
    passphrases: Vec<(String, String)>,
    /// Calls that iwd never answers: a method name, or a property name for `Get`.
    silent: BTreeSet<&'static str>,
    /// Calls that iwd refuses, by the same names, with the message of the error.
    failing: HashMap<&'static str, &'static str>,
    /// How long iwd takes to answer a call, after it has done what the call asks.
    delays: HashMap<&'static str, Duration>,
    /// How long iwd lists a known network after answering `Forget`.
    removal_delay: Duration,
    radio: Radio,
    /// `EnableNetworkConfiguration=` in `main.conf`. `None` if iwd does not report it.
    configures_network: Option<bool>,
    /// Tells the `Connect` that is running that `Disconnect` was called.
    interrupt: Arc<Notify>,
    /// Tells the `Connect` that waits for a passphrase that a network has gone.
    lost: Arc<Notify>,
}

impl State {
    fn known(&self, ssid: &str, kind: &str) -> Option<&Known> {
        self.known
            .iter()
            .find(|known| known.ssid == ssid && known.kind == kind)
    }

    fn find_network(&self, path: &str) -> Option<(usize, usize)> {
        self.stations.iter().enumerate().find_map(|(s, station)| {
            station
                .networks
                .iter()
                .position(|network| network_path(station.index, network.ssid, network.kind) == path)
                .map(|n| (s, n))
        })
    }

    fn object_paths(&self) -> Vec<String> {
        let mut paths = vec![ROOT.to_owned(), format!("{ROOT}/0")];
        for station in &self.stations {
            paths.push(station.path());
            for network in &station.networks {
                paths.push(network_path(station.index, network.ssid, network.kind));
            }
        }
        paths.extend(self.known.iter().map(|k| known_path(k.ssid, k.kind)));
        paths
    }

    /// In the order iwd adds them. It adds `Properties` itself, to each object but `/`, where
    /// `l_dbus_object_manager_enable` puts `ObjectManager`.
    fn interfaces(&self, path: &str) -> Vec<&'static str> {
        if path == "/" {
            vec![OBJECT_MANAGER]
        } else if path == ROOT {
            vec![DAEMON, PROPERTIES, AGENT_MANAGER]
        } else if path == format!("{ROOT}/0") {
            vec!["net.connman.iwd.Adapter", PROPERTIES]
        } else if self.stations.iter().any(|station| station.path() == path) {
            vec![DEVICE, PROPERTIES, STATION]
        } else if self.find_network(path).is_some() {
            vec![NETWORK, PROPERTIES]
        } else if self
            .known
            .iter()
            .any(|k| known_path(k.ssid, k.kind) == path)
        {
            vec![KNOWN_NETWORK, PROPERTIES]
        } else {
            Vec::new()
        }
    }

    /// Introspection XML as ell writes it: this object's interfaces, then the names of
    /// its immediate children.
    fn introspect(&self, path: &str) -> String {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let children: BTreeSet<String> = self
            .object_paths()
            .iter()
            .filter_map(|object| object.strip_prefix(&prefix))
            .filter_map(|rest| rest.split('/').next())
            .map(str::to_owned)
            .collect();

        let mut xml = String::from(
            "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n\
             \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n<node>\n",
        );
        let interfaces = self.interfaces(path);
        if !interfaces.is_empty() {
            for interface in [INTROSPECTABLE].into_iter().chain(interfaces) {
                xml.push_str(&format!(
                    "\t<interface name=\"{interface}\">\n\t</interface>\n"
                ));
            }
        }
        for child in children {
            xml.push_str(&format!("\t<node name=\"{child}\"/>\n"));
        }
        xml.push_str("</node>\n");
        xml
    }

    /// The properties of one interface. A property that iwd's getter declines to fill,
    /// such as `KnownNetwork` on an unsaved network, is simply absent.
    fn properties(&self, path: &str, interface: &str) -> HashMap<String, Variant<'static>> {
        let mut properties = HashMap::new();
        let mut set = |name: &str, value: Variant<'static>| {
            properties.insert(name.to_owned(), value);
        };

        match interface {
            DEVICE => {
                if let Some(station) = self.stations.iter().find(|s| s.path() == path) {
                    set("Name", station.name.clone().into());
                }
            }
            STATION => {
                if let Some(station) = self.stations.iter().find(|s| s.path() == path) {
                    set("State", station.state.into());
                    set("Scanning", station.scanning.into());
                    if let Some(network) = station.networks.iter().find(|n| n.connected) {
                        let network = network_path(station.index, network.ssid, network.kind);
                        set("ConnectedNetwork", object_path(network));
                    }
                }
            }
            NETWORK => {
                if let Some((s, n)) = self.find_network(path) {
                    let network = &self.stations[s].networks[n];
                    set("Name", network.ssid.into());
                    set("Type", network.kind.into());
                    set("Connected", network.connected.into());
                    set("Device", object_path(self.stations[s].path()));
                    if self.known(network.ssid, network.kind).is_some() {
                        let known = known_path(network.ssid, network.kind);
                        set("KnownNetwork", object_path(known));
                    }
                }
            }
            KNOWN_NETWORK => {
                let found = self
                    .known
                    .iter()
                    .find(|k| known_path(k.ssid, k.kind) == path);
                if let Some(known) = found {
                    set("Name", known.ssid.into());
                    set("Type", known.kind.into());
                    set("Hidden", false.into());
                    set("AutoConnect", true.into());
                }
            }
            _ => {}
        }

        properties
    }

    /// The reply to `GetManagedObjects` on `/`: each object below it that has an interface, `/`
    /// too, with the properties of each interface (`collect_objects` in ell). Nodes in between,
    /// such as `/net`, have none and are left out.
    fn managed_objects(&self) -> HashMap<OwnedObjectPath, Interfaces> {
        let paths = ["/".to_owned()].into_iter().chain(self.object_paths());
        paths
            .map(|path| {
                let interfaces = self.interfaces(&path).into_iter();
                let interfaces = interfaces
                    .map(|interface| (interface, self.properties(&path, interface)))
                    .collect();
                (owned(path), interfaces)
            })
            .collect()
    }

    /// iwd's order: the connected network, then saved ones, then the rest, each group by
    /// signal (`network_rank_update` in `network.c`, simplified).
    fn ordered_networks(&self, station: &Station) -> Vec<(OwnedObjectPath, i16)> {
        let mut networks: Vec<&Network> = station.networks.iter().collect();
        networks.sort_by_key(|network| {
            std::cmp::Reverse((
                network.connected,
                self.known(network.ssid, network.kind).is_some(),
                network.signal,
            ))
        });

        networks
            .into_iter()
            .map(|network| {
                let path = network_path(station.index, network.ssid, network.kind);
                (owned(path), network.signal)
            })
            .collect()
    }
}

/// The interfaces of one object, each with its properties.
type Interfaces = HashMap<&'static str, HashMap<String, Variant<'static>>>;

fn owned(path: String) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).expect("valid object path")
}

fn object_path(path: String) -> Variant<'static> {
    Variant::from(ObjectPath::try_from(path).expect("valid object path"))
}

fn not_found() -> Failure {
    Failure(
        "org.freedesktop.DBus.Error.NotFound",
        "No matching method found".into(),
    )
}

fn invalid_args(message: String) -> Failure {
    Failure("org.freedesktop.DBus.Error.InvalidArgs", message)
}

fn iwd_error(name: &'static str, message: &str) -> Failure {
    Failure(name, message.into())
}

/// The name that `RunningIwd::silence` and `delay` know a call by.
fn call_name(call: &Message) -> Result<String, Failure> {
    let member = call.header().member().map(|m| m.to_string());
    if member.as_deref() == Some("Get") {
        let property: (String, String) = call.body().deserialize().map_err(|_| not_found())?;
        return Ok(property.1);
    }
    Ok(member.unwrap_or_default())
}

#[derive(Clone)]
pub struct MockIwd {
    state: Arc<Mutex<State>>,
}

pub struct RunningIwd {
    mock: MockIwd,
    connection: Connection,
}

impl RunningIwd {
    pub fn owner(&self) -> OwnedUniqueName {
        self.connection.unique_name().expect("a bus name").clone()
    }

    /// Ends iwd as a crash does. Calls that still wait get no answer from it.
    pub async fn stop(self) {
        self.connection.close().await.expect("an open connection");
    }

    /// Adds an adapter that is switched on, and announces it.
    pub async fn plug_in(&self, station: Station) {
        let path = station.path();
        self.mock.lock().stations.push(station);
        self.announce_object(&path, &[DEVICE, STATION]).await;
    }

    /// Switches an adapter off, and announces that. iwd keeps its device then, which this mock
    /// does not.
    pub async fn unplug(&self, index: u32) {
        let mut stations = std::mem::take(&mut self.mock.lock().stations);
        stations.retain(|station| station.index != index);
        self.mock.lock().stations = stations;
        let removed = (owned(station_path(index)), vec![STATION]);
        self.connection
            .emit_signal(
                None::<&str>,
                "/",
                OBJECT_MANAGER,
                "InterfacesRemoved",
                &removed,
            )
            .await
            .expect("signal");
    }

    /// A network comes into range, and iwd announces its object.
    pub async fn discover(&self, index: u32, network: Network) {
        let path = network_path(index, network.ssid, network.kind);
        for station in &mut self.mock.lock().stations {
            if station.index == index {
                station.networks.push(network.clone());
            }
        }
        self.announce_object(&path, &[NETWORK]).await;
    }

    async fn announce_object(&self, path: &str, interfaces: &[&str]) {
        let added: HashMap<_, _> = {
            let state = self.mock.lock();
            let interfaces = interfaces.iter();
            interfaces
                .map(|interface| (*interface, state.properties(path, interface)))
                .collect()
        };
        let added = (owned(path.into()), added);
        self.connection
            .emit_signal(None::<&str>, "/", OBJECT_MANAGER, "InterfacesAdded", &added)
            .await
            .expect("signal");
    }

    pub fn calls(&self) -> Vec<String> {
        self.mock.lock().calls.clone()
    }

    /// How many calls have arrived so far, of any kind.
    pub fn call_count(&self) -> usize {
        self.mock.lock().received
    }

    pub fn passphrases(&self) -> Vec<(String, String)> {
        self.mock.lock().passphrases.clone()
    }

    pub fn registered_agents(&self) -> usize {
        self.mock.lock().agents.len()
    }

    pub fn is_saved(&self, ssid: &str, kind: &str) -> bool {
        self.mock.lock().known(ssid, kind).is_some()
    }

    pub fn station_state(&self, index: u32) -> &'static str {
        let state = self.mock.lock();
        let station = state.stations.iter().find(|s| s.index == index);
        station.expect("station").state
    }

    /// Tells which network a station is connected to.
    pub fn joined(&self, index: u32) -> impl Fn() -> Option<&'static str> + Send + 'static {
        let mock = self.mock.clone();
        move || {
            let state = mock.lock();
            let station = state.stations.iter().find(|s| s.index == index)?;
            let network = station.networks.iter().find(|network| network.connected);
            network.map(|network| network.ssid)
        }
    }

    /// Someone gives the adapter another name. iwd keeps its objects.
    pub fn rename(&self, index: u32, name: &str) {
        for station in &mut self.mock.lock().stations {
            if station.index == index {
                station.name = name.into();
            }
        }
    }

    pub fn set_configures_network(&self, enabled: Option<bool>) {
        self.mock.lock().configures_network = enabled;
    }

    pub fn set_radio(&self, radio: Radio) {
        self.mock.lock().radio = radio;
    }

    /// From now on, never answer calls to `name`.
    pub fn silence(&self, name: &'static str) {
        self.mock.lock().silent.insert(name);
    }

    /// From now on, refuse calls to `name` with this message.
    pub fn fail(&self, name: &'static str, message: &'static str) {
        self.mock.lock().failing.insert(name, message);
    }

    /// From now on, answer calls to `name` only after `delay`.
    pub fn delay(&self, name: &'static str, delay: Duration) {
        self.mock.lock().delays.insert(name, delay);
    }

    /// From now on, list a known network for `delay` after answering `Forget`.
    pub fn delay_removal(&self, delay: Duration) {
        self.mock.lock().removal_delay = delay;
    }

    /// Wait until iwd has received a call.
    pub async fn received(&self, call: &str) {
        let waiting = async {
            while !self.calls().iter().any(|received| received == call) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(super::CALL_TIMEOUT, waiting)
            .await
            .unwrap_or_else(|_| panic!("no call {call:?} in {:?}", self.calls()));
    }

    /// Ask the first registered agent for the passphrase of a network, outside of any `Connect`.
    /// Returns the name of the error if it refuses.
    pub async fn ask_agent(&self, network: &str) -> Result<String, String> {
        let agent = self.mock.lock().agents.first().cloned();
        let (owner, agent) = agent.expect("a registered agent");
        let reply = ask_agent(&self.connection, &owner, &agent, network).await;
        reply.map_err(|error| {
            let (name, _) = bus_error::reply(&error).expect("an error reply");
            name.to_string()
        })
    }

    /// A network goes out of range. iwd removes its object and keeps a saved profile.
    pub fn lose(&self, path: &str) {
        let mut state = self.mock.lock();
        let (station, network) = state.find_network(path).expect("network");
        state.stations[station].networks.remove(network);
        state.lost.notify_waiters();
    }

    /// Announce the state of a station again, although it is the same.
    pub async fn repeat_station_state(&self, index: u32) {
        let (path, state) = (station_path(index), self.station_state(index));
        changed(&self.connection, &path, STATION, "State", state.into())
            .await
            .expect("signal");
    }

    /// Change a station's state and announce it, as iwd does.
    pub async fn set_station_state(&self, index: u32, value: &'static str) {
        for station in &mut self.mock.lock().stations {
            if station.index == index {
                station.state = value;
            }
        }
        changed(
            &self.connection,
            &station_path(index),
            STATION,
            "State",
            value.into(),
        )
        .await
        .expect("signal");
    }
}

async fn ask_agent(
    connection: &Connection,
    owner: &str,
    agent: &OwnedObjectPath,
    network: &str,
) -> zbus::Result<String> {
    let reply = connection
        .call_method(
            Some(owner),
            agent,
            Some("net.connman.iwd.Agent"),
            "RequestPassphrase",
            &ObjectPath::try_from(network).expect("valid object path"),
        )
        .await?;
    reply.body().deserialize()
}

/// `PropertiesChanged` for one property that has a new value.
async fn changed(
    connection: &Connection,
    path: &str,
    interface: &str,
    property: &str,
    value: Variant<'_>,
) -> zbus::Result<()> {
    let values = HashMap::from([(property, value)]);
    connection
        .emit_signal(
            None::<&str>,
            path,
            PROPERTIES,
            "PropertiesChanged",
            &(interface, values, Vec::<&str>::new()),
        )
        .await
}

impl MockIwd {
    pub async fn start(
        bus: &PrivateBus,
        stations: Vec<Station>,
        out_of_range: Vec<(&'static str, &'static str)>,
    ) -> RunningIwd {
        let mut state = State {
            configures_network: Some(false),
            ..State::default()
        };
        for network in stations.iter().flat_map(|station| &station.networks) {
            if let Some(passphrase) = network.saved
                && state.known(network.ssid, network.kind).is_none()
            {
                state.known.push(Known {
                    ssid: network.ssid,
                    kind: network.kind,
                    passphrase,
                });
            }
        }
        for (ssid, kind) in out_of_range {
            state.known.push(Known {
                ssid,
                kind,
                passphrase: "correct horse",
            });
        }
        state.stations = stations;

        let mock = Self {
            state: Arc::new(Mutex::new(state)),
        };
        let handler = mock.clone();
        let connection = bus
            .serve("net.connman.iwd", move |connection, call| {
                let mock = handler.clone();
                async move { mock.dispatch(connection, call).await }
            })
            .await;

        RunningIwd { mock, connection }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("mock state")
    }

    async fn dispatch(self, connection: Connection, call: Message) -> zbus::Result<()> {
        let header = call.header();
        self.lock().received += 1;
        // `handle` replies itself unless it fails.
        match self.handle(&connection, &header, &call).await {
            Ok(()) => Ok(()),
            Err(Failure(name, message)) => connection.reply_error(&header, name, &message).await,
        }
    }

    /// Sends a reply, late if the test asked for that.
    async fn answer(
        &self,
        name: &str,
        reply: impl Future<Output = zbus::Result<()>>,
    ) -> Result<(), Failure> {
        let delay = self.lock().delays.get(name).copied();
        tokio::time::sleep(delay.unwrap_or_default()).await;
        reply.await.map_err(|_| not_found())
    }

    /// Replies itself on success, and returns the error to send otherwise.
    async fn handle(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        call: &Message,
    ) -> Result<(), Failure> {
        let path = header.path().map(|p| p.to_string()).unwrap_or_default();
        let interface = header
            .interface()
            .map(|i| i.to_string())
            .unwrap_or_default();
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        let name = call_name(call)?;
        let silent = self.lock().silent.contains(name.as_str());
        if silent {
            self.lock().calls.push(format!("{name} {path}"));
            return Ok(());
        }
        let failing = self.lock().failing.get(name.as_str()).copied();
        if let Some(message) = failing {
            return Err(iwd_error("net.connman.iwd.Failed", message));
        }
        let body = call.body();
        let no_arguments = body.signature().to_string().is_empty();
        let sent = |result: zbus::Result<()>| result.map_err(|_| not_found());

        match (interface.as_str(), member.as_str()) {
            (INTROSPECTABLE, "Introspect") if no_arguments => {
                let xml = self.lock().introspect(&path);
                self.answer(&name, connection.reply(header, &xml)).await
            }
            (PROPERTIES, "Get") => {
                let (interface, property): (String, String) =
                    body.deserialize().map_err(|_| not_found())?;
                let value = self.get(&path, &interface, &property)?;
                self.answer(&name, connection.reply(header, &value)).await
            }
            (PROPERTIES, "GetAll") => {
                let interface: String = body.deserialize().map_err(|_| not_found())?;
                let properties = {
                    let state = self.lock();
                    if !state.interfaces(&path).contains(&interface.as_str()) {
                        return Err(invalid_args(format!("Object has no interface {interface}")));
                    }
                    state.properties(&path, &interface)
                };
                self.answer(&name, connection.reply(header, &properties))
                    .await
            }
            _ if !self.lock().interfaces(&path).contains(&interface.as_str()) => Err(not_found()),
            (STATION, "GetOrderedNetworks") if no_arguments => {
                let networks = {
                    let state = self.lock();
                    let station = state.stations.iter().find(|s| s.path() == path);
                    state.ordered_networks(station.ok_or_else(not_found)?)
                };
                self.answer(&name, connection.reply(header, &(networks,)))
                    .await
            }
            (OBJECT_MANAGER, "GetManagedObjects") if no_arguments => {
                let objects = self.lock().managed_objects();
                self.answer(&name, connection.reply(header, &objects)).await
            }
            (DAEMON, "GetInfo") if no_arguments => {
                // `daemon_get_info` in `main.c`.
                let mut info: HashMap<&str, Variant<'_>> = HashMap::from([
                    ("Version", "3.12".into()),
                    ("StateDirectory", "/var/lib/iwd".into()),
                ]);
                if let Some(enabled) = self.lock().configures_network {
                    info.insert("NetworkConfigurationEnabled", enabled.into());
                }
                self.answer(&name, connection.reply(header, &info)).await
            }
            (STATION, "Scan") if no_arguments => self.scan(connection, header, &path).await,
            (STATION, "Disconnect") if no_arguments => {
                self.lock().calls.push(format!("Disconnect {path}"));
                let state = {
                    let mut state = self.lock();
                    let station = state.stations.iter_mut().find(|s| s.path() == path);
                    let station = station.ok_or_else(not_found)?;
                    let before = station.state;
                    if before == "connecting" {
                        station.state = "disconnected";
                        state.interrupt.notify_one();
                    }
                    before
                };
                if state == "disconnecting" {
                    return Err(iwd_error(
                        "net.connman.iwd.InProgress",
                        "Operation already in progress",
                    ));
                }
                self.drop_connection(connection, &path)
                    .await
                    .map_err(|_| not_found())?;
                self.answer(&name, connection.reply(header, &())).await
            }
            (NETWORK, "Connect") if no_arguments => {
                self.connect(connection, header, &path).await?;
                self.answer(&name, connection.reply(header, &())).await
            }
            (KNOWN_NETWORK, "Forget") if no_arguments => {
                self.lock().calls.push(format!("Forget {path}"));
                self.answer(&name, connection.reply(header, &())).await?;
                // iwd answers first; its file watch then removes the object.
                let delay = self.lock().removal_delay;
                // Even a sleep of no time would let the caller go on first.
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                sent(self.remove_known(connection, &path).await)
            }
            (AGENT_MANAGER, "RegisterAgent" | "UnregisterAgent") => {
                let agent: OwnedObjectPath = body.deserialize().map_err(|_| not_found())?;
                let owner = header.sender().ok_or_else(not_found)?.to_string();
                {
                    let mut state = self.lock();
                    state.calls.push(member.clone());
                    let existing = state.agents.iter().position(|(name, _)| *name == owner);
                    match (member.as_str(), existing) {
                        ("RegisterAgent", None) => state.agents.push((owner, agent)),
                        ("RegisterAgent", Some(_)) => {
                            return Err(iwd_error(
                                "net.connman.iwd.AlreadyExists",
                                "Object already exists",
                            ));
                        }
                        (_, Some(index)) => {
                            state.agents.remove(index);
                        }
                        (_, None) => {
                            return Err(iwd_error("net.connman.iwd.NotFound", "Object not found"));
                        }
                    }
                }
                self.answer(&name, connection.reply(header, &())).await
            }
            _ => Err(not_found()),
        }
    }

    fn get(
        &self,
        path: &str,
        interface: &str,
        property: &str,
    ) -> Result<Variant<'static>, Failure> {
        let state = self.lock();
        if !state.interfaces(path).contains(&interface) {
            return Err(invalid_args(format!("Object has no interface {interface}")));
        }
        if let Some(value) = state.properties(path, interface).remove(property) {
            return Ok(value);
        }

        let declined = matches!(
            (interface, property),
            (STATION, "ConnectedNetwork") | (NETWORK, "KnownNetwork")
        );
        Err(if declined {
            Failure(
                "org.freedesktop.DBus.Error.Failed",
                "Getting property value failed".into(),
            )
        } else {
            invalid_args(format!("Unknown Property {property}"))
        })
    }

    async fn scan(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        path: &str,
    ) -> Result<(), Failure> {
        {
            let mut state = self.lock();
            state.calls.push(format!("Scan {path}"));
            let station = state.stations.iter_mut().find(|s| s.path() == path);
            let station = station.ok_or_else(not_found)?;
            if station.scanning || matches!(station.state, "connecting" | "roaming") {
                return Err(iwd_error(
                    "net.connman.iwd.InProgress",
                    "Operation already in progress",
                ));
            }
            station.scanning = true;
        }

        let announce = async {
            connection.reply(header, &()).await?;
            changed(connection, path, STATION, "Scanning", true.into()).await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
            for station in &mut self.lock().stations {
                if station.path() == path {
                    station.scanning = false;
                }
            }
            changed(connection, path, STATION, "Scanning", false.into()).await
        };
        announce.await.map_err(|_| not_found())
    }

    /// `network_connect` and `station_connect_cb`, without the radio.
    async fn connect(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        path: &str,
    ) -> Result<(), Failure> {
        let (network, saved, agent) = {
            let mut state = self.lock();
            state.calls.push(format!("Connect {path}"));
            let (s, n) = state.find_network(path).ok_or_else(not_found)?;
            let network = state.stations[s].networks[n].clone();
            if network.connected {
                return Ok(());
            }
            let saved = state
                .known(network.ssid, network.kind)
                .map(|known| known.passphrase);
            // The caller's own agent, else the first one registered (`get_agent`).
            let sender = header.sender().map(|name| name.to_string());
            let agent = state
                .agents
                .iter()
                .find(|(owner, _)| Some(owner) == sender.as_ref())
                .or_else(|| state.agents.first())
                .cloned();
            (network, saved, agent)
        };

        match network.kind {
            "open" => {}
            "8021x" => match saved {
                None => return Err(iwd_error("net.connman.iwd.NotConfigured", "Not configured")),
                // iwd asks for what the profile leaves out (`network_connect_8021x`).
                Some("") => {
                    let (owner, agent) = agent.ok_or_else(|| {
                        iwd_error("net.connman.iwd.NoAgent", "No Agent registered")
                    })?;
                    let network = ObjectPath::try_from(path).expect("valid object path");
                    let interface = Some("net.connman.iwd.Agent");
                    let question = (network, "user@example.org");
                    connection
                        .call_method(
                            Some(&*owner),
                            &agent,
                            interface,
                            "RequestUserPassword",
                            &question,
                        )
                        .await
                        .map_err(|_| iwd_error("net.connman.iwd.Aborted", "Operation aborted"))?;
                }
                Some(_) => {}
            },
            "psk" => {
                let must_ask = self.lock().ask_again.remove(path);
                let passphrase = match saved.filter(|_| !must_ask) {
                    Some(saved) => saved.to_owned(),
                    None => {
                        let (owner, agent) = agent.ok_or_else(|| {
                            iwd_error("net.connman.iwd.NoAgent", "No Agent registered")
                        })?;
                        self.request_passphrase(connection, &owner, &agent, path)
                            .await?
                    }
                };
                if passphrase != network.passphrase {
                    self.lock().ask_again.insert(path.to_owned());
                    return Err(iwd_error("net.connman.iwd.Failed", "Operation failed"));
                }
            }
            _ => {
                return Err(iwd_error(
                    "net.connman.iwd.NotSupported",
                    "Operation not supported",
                ));
            }
        }

        let station = path
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .unwrap_or("");
        self.use_radio(connection, station).await?;
        let finish = async {
            self.drop_connection(connection, station).await?;
            {
                let mut state = self.lock();
                if let Some((s, n)) = state.find_network(path) {
                    state.stations[s].state = "connected";
                    state.stations[s].networks[n].connected = true;
                }
                // A successful connection leaves a saved profile with the passphrase that worked
                // (`network_sync_settings`).
                let known = state.known.iter_mut();
                let mut same = known.filter(|k| k.ssid == network.ssid && k.kind == network.kind);
                match same.next() {
                    Some(known) => known.passphrase = network.passphrase,
                    None => state.known.push(Known {
                        ssid: network.ssid,
                        kind: network.kind,
                        passphrase: network.passphrase,
                    }),
                }
            }
            changed(connection, station, STATION, "State", "connected".into()).await?;
            changed(connection, path, NETWORK, "Connected", true.into()).await
        };
        finish.await.map_err(|_| not_found())
    }

    /// The part of `Connect` that `Disconnect` can interrupt.
    async fn use_radio(&self, connection: &Connection, station: &str) -> Result<(), Failure> {
        let set_state = |value| {
            let mut state = self.lock();
            let found = state.stations.iter_mut().find(|s| s.path() == station);
            found.map(|found| std::mem::replace(&mut found.state, value))
        };
        let (radio, interrupt) = {
            let state = self.lock();
            (state.radio, state.interrupt.clone())
        };

        if !radio.leaving.is_zero() {
            self.drop_connection(connection, station)
                .await
                .map_err(|_| not_found())?;
            set_state("disconnecting");
            tokio::time::sleep(radio.leaving).await;
            set_state("disconnected");
        }
        if radio.joining.is_zero() {
            return Ok(());
        }

        set_state("connecting");
        tokio::select! {
            () = tokio::time::sleep(radio.joining) => Ok(()),
            () = interrupt.notified() => {
                if radio.joining_is_dhcp {
                    std::future::pending::<()>().await;
                }
                Err(iwd_error("net.connman.iwd.Aborted", "Operation aborted"))
            }
        }
    }

    async fn request_passphrase(
        &self,
        connection: &Connection,
        owner: &str,
        agent: &OwnedObjectPath,
        network: &str,
    ) -> Result<String, Failure> {
        let lost = self.lock().lost.clone();
        let aborted = || iwd_error("net.connman.iwd.Aborted", "Operation aborted");
        let passphrase = tokio::select! {
            // `passphrase_callback` treats every error of the agent the same.
            answer = ask_agent(connection, owner, agent, network) => {
                answer.map_err(|_| aborted())?
            }
            // `network_unregister` cancels the request.
            () = lost.notified() => return Err(aborted()),
        };
        self.lock()
            .passphrases
            .push((network.to_owned(), passphrase.clone()));

        // `crypto_passphrase_is_valid`
        if !(8..=63).contains(&passphrase.len()) {
            return Err(iwd_error(
                "net.connman.iwd.InvalidFormat",
                "Argument format is invalid",
            ));
        }
        Ok(passphrase)
    }

    /// Disconnect a station, if it is connected to anything.
    async fn drop_connection(&self, connection: &Connection, station: &str) -> zbus::Result<()> {
        let dropped = {
            let mut state = self.lock();
            let Some(found) = state.stations.iter_mut().find(|s| s.path() == station) else {
                return Ok(());
            };
            if found.state == "disconnected" {
                return Ok(());
            }
            found.state = "disconnected";
            let index = found.index;
            found
                .networks
                .iter_mut()
                .filter(|network| network.connected)
                .map(|network| {
                    network.connected = false;
                    network_path(index, network.ssid, network.kind)
                })
                .collect::<Vec<_>>()
        };

        for network in dropped {
            changed(connection, &network, NETWORK, "Connected", false.into()).await?;
        }
        changed(connection, station, STATION, "State", "disconnected".into()).await
    }

    /// Removing a profile disconnects a station that was connected through it
    /// (`emit_known_network_removed`).
    async fn remove_known(&self, connection: &Connection, path: &str) -> zbus::Result<()> {
        let disconnect: Vec<String> = {
            let mut state = self.lock();
            let Some(index) = state
                .known
                .iter()
                .position(|k| known_path(k.ssid, k.kind) == path)
            else {
                return Ok(());
            };
            let known = state.known.remove(index);
            state
                .stations
                .iter()
                .filter(|station| {
                    station
                        .networks
                        .iter()
                        .any(|n| n.connected && n.ssid == known.ssid && n.kind == known.kind)
                })
                .map(Station::path)
                .collect()
        };

        for station in disconnect {
            self.drop_connection(connection, &station).await?;
        }
        Ok(())
    }
}
