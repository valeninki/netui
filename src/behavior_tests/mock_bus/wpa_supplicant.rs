//! A mock of the parts of wpa_supplicant 2.12 that netui uses to scan, list and forget networks.
//!
//! Names, signatures and values follow `wpa_supplicant/dbus/dbus_new.c`,
//! `dbus_new_handlers.c` and `config.c`. netui reaches these objects through properties and
//! never introspects them, so zbus's object server can stand in for the real service.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::pending,
    sync::{Arc, Mutex},
    time::Duration,
};

use zbus::{
    Connection, OwnedObjectPath, OwnedVariant, Variant, fdo, interface, names::OwnedUniqueName,
};

use super::PrivateBus;

const ROOT: &str = "/fi/w1/wpa_supplicant1";

type Properties = HashMap<String, OwnedVariant>;

fn path(path: String) -> OwnedObjectPath {
    path.try_into().expect("object path")
}

fn interface_path(index: u32) -> String {
    format!("{ROOT}/Interfaces/{index}")
}

pub fn profile_path(interface: u32, number: u32) -> String {
    format!("{}/Networks/{number}", interface_path(interface))
}

fn value<'a>(value: impl Into<Variant<'a>>) -> OwnedVariant {
    value.into().try_into().expect("no file descriptors")
}

/// One access point in a scan result.
#[derive(Clone)]
pub struct Bss {
    pub ssid: &'static [u8],
    pub signal: i16,
    /// `KeyMgmt` of the RSN element. Empty if the access point sends no such element.
    pub key_mgmt: &'static [&'static str],
}

#[interface(name = "fi.w1.wpa_supplicant1.BSS")]
impl Bss {
    #[zbus(property, name = "SSID")]
    fn ssid(&self) -> Vec<u8> {
        self.ssid.to_vec()
    }

    #[zbus(property)]
    fn signal(&self) -> i16 {
        self.signal
    }

    #[zbus(property)]
    fn privacy(&self) -> bool {
        !self.key_mgmt.is_empty()
    }

    #[zbus(property, name = "WPA")]
    fn wpa(&self) -> Properties {
        Properties::new()
    }

    #[zbus(property, name = "RSN")]
    fn rsn(&self) -> Properties {
        if self.key_mgmt.is_empty() {
            return Properties::new();
        }
        Properties::from([("KeyMgmt".into(), value(self.key_mgmt.to_vec()))])
    }
}

/// The `ssid` and `key_mgmt` of a saved profile, as wpa_supplicant writes them.
type Saved = (&'static str, &'static str);

struct Profile(Saved);

#[interface(name = "fi.w1.wpa_supplicant1.Network")]
impl Profile {
    #[zbus(property)]
    fn properties(&self) -> Properties {
        let Self((ssid, key_mgmt)) = self;
        Properties::from([
            ("ssid".into(), value(*ssid)),
            ("key_mgmt".into(), value(*key_mgmt)),
        ])
    }
}

#[derive(Default)]
struct State {
    /// Saved profiles by interface and number.
    profiles: BTreeMap<(u32, u32), Saved>,
    calls: Vec<String>,
    /// How long `RemoveNetwork` takes to answer.
    remove_delay: Duration,
    /// Methods and properties of an interface that are never answered.
    silent: BTreeSet<&'static str>,
    /// What `Scan` fails with.
    scan_error: Option<&'static str>,
}

struct Interface {
    index: u32,
    bsses: usize,
    state: Arc<Mutex<State>>,
}

impl Interface {
    async fn unless_silent(&self, name: &str) {
        let silent = self.state.lock().expect("mock state").silent.contains(name);
        if silent {
            pending().await
        }
    }
}

#[interface(name = "fi.w1.wpa_supplicant1.Interface")]
impl Interface {
    /// The scan is over at once, so `Scanning` is never true.
    async fn scan(&self, _args: Properties) -> fdo::Result<()> {
        self.unless_silent("Scan").await;
        let mut state = self.state.lock().expect("mock state");
        state.calls.push(format!("Scan {}", self.index));
        match state.scan_error {
            Some(error) => Err(fdo::Error::Failed(error.into())),
            None => Ok(()),
        }
    }

    #[zbus(property)]
    async fn scanning(&self) -> bool {
        self.unless_silent("Scanning").await;
        false
    }

    #[zbus(property, name = "BSSs")]
    async fn bsses(&self) -> Vec<OwnedObjectPath> {
        self.unless_silent("BSSs").await;
        (0..self.bsses)
            .map(|number| path(format!("{}/BSSs/{number}", interface_path(self.index))))
            .collect()
    }

    #[zbus(property, name = "CurrentBSS")]
    fn current_bss(&self) -> OwnedObjectPath {
        path("/".into())
    }

    #[zbus(property)]
    fn networks(&self) -> Vec<OwnedObjectPath> {
        let state = self.state.lock().expect("mock state");
        state
            .profiles
            .keys()
            .filter(|(interface, _)| *interface == self.index)
            .map(|(interface, number)| path(profile_path(*interface, *number)))
            .collect()
    }

    #[zbus(property)]
    fn ifname(&self) -> String {
        format!("wlan{}", self.index)
    }

    async fn remove_network(&self, network: OwnedObjectPath) -> fdo::Result<()> {
        let delay = {
            let mut state = self.state.lock().expect("mock state");
            state.calls.push(format!("RemoveNetwork {network}"));
            let index = self.index;
            let before = state.profiles.len();
            state.profiles.retain(|(interface, number), _| {
                *interface != index || profile_path(index, *number) != network.as_str()
            });
            if state.profiles.len() == before {
                return Err(fdo::Error::InvalidArgs(network.to_string()));
            }
            state.remove_delay
        };
        tokio::time::sleep(delay).await;
        Ok(())
    }

    fn save_config(&self) {
        let mut state = self.state.lock().expect("mock state");
        state.calls.push(format!("SaveConfig {}", self.index));
    }
}

struct Manager {
    interfaces: u32,
}

#[interface(name = "fi.w1.wpa_supplicant1")]
impl Manager {
    #[zbus(property)]
    fn interfaces(&self) -> Vec<OwnedObjectPath> {
        (0..self.interfaces)
            .map(|index| path(interface_path(index)))
            .collect()
    }
}

pub struct MockWpaSupplicant {
    connection: Connection,
    state: Arc<Mutex<State>>,
}

impl MockWpaSupplicant {
    /// One interface per entry: what it sees, and what is saved for it.
    pub async fn start(bus: &PrivateBus, interfaces: Vec<(Vec<Bss>, Vec<Saved>)>) -> Self {
        let connection = bus.connect().await;
        let state = Arc::new(Mutex::new(State::default()));
        let mock = Self { connection, state };
        let server = mock.connection.object_server();

        let manager = Manager {
            interfaces: interfaces.len() as u32,
        };
        server.at(ROOT, manager).await.expect("manager");
        for (index, (bsses, profiles)) in (0..).zip(interfaces) {
            let interface = Interface {
                index,
                bsses: bsses.len(),
                state: mock.state.clone(),
            };
            let interface_path = interface_path(index);
            server
                .at(interface_path.as_str(), interface)
                .await
                .expect("interface");
            for (number, bss) in bsses.into_iter().enumerate() {
                let path = format!("{interface_path}/BSSs/{number}");
                server.at(path, bss).await.expect("BSS");
            }
            for (number, saved) in (0..).zip(profiles) {
                mock.save(index, number, saved).await;
            }
        }

        let name = "fi.w1.wpa_supplicant1";
        mock.connection.request_name(name).await.expect("bus name");
        mock
    }

    pub fn owner(&self) -> OwnedUniqueName {
        self.connection.unique_name().expect("a bus name").clone()
    }

    pub async fn stop(self) {
        self.connection.close().await.expect("an open connection");
    }

    /// Save a profile under a number, replacing what had that number before.
    pub async fn save(&self, interface: u32, number: u32, saved: Saved) {
        let server = self.connection.object_server();
        let path = profile_path(interface, number);
        let _ = server.remove::<Profile, _>(path.as_str()).await;
        server.at(path, Profile(saved)).await.expect("profile");
        let mut state = self.state.lock().expect("mock state");
        state.profiles.insert((interface, number), saved);
    }

    /// From now on, never answer calls to this method or property of an interface.
    pub fn silence(&self, name: &'static str) {
        let mut state = self.state.lock().expect("mock state");
        state.silent.insert(name);
    }

    /// From now on, `Scan` fails with this message.
    pub fn fail_scans(&self, error: &'static str) {
        self.state.lock().expect("mock state").scan_error = Some(error);
    }

    /// Announce that a scan has ended, as wpa_supplicant does.
    pub async fn announce_scan(&self, interface: u32) {
        let path = interface_path(interface);
        let interface = "fi.w1.wpa_supplicant1.Interface";
        self.connection
            .emit_signal(None::<&str>, path, interface, "ScanDone", &true)
            .await
            .expect("signal");
    }

    pub fn delay_removal(&self, delay: Duration) {
        self.state.lock().expect("mock state").remove_delay = delay;
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().expect("mock state").calls.clone()
    }
}
