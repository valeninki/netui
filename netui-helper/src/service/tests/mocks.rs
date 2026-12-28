//! Mocks of polkit and of the parts of systemd 262 that the helper uses.
//!
//! networkd reads the test's directories when it starts and on `Reload`, as the real one does,
//! and says which file a link uses. Names, signatures and errors follow
//! `src/network/networkd-manager-bus.c`, `networkd-json.c` and `src/resolve/resolved-bus.c`.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use serde_json::json;
use zbus::{Connection, DBusError, OwnedObjectPath, OwnedVariant, interface, message::Header};

use super::daemon::PrivateBus;
use crate::{networkd::load_match, own_file::Directories, test_directories::names_in};

/// The mode that resolved uses for links without one.
const GLOBAL_MODE: &str = "opportunistic";

#[derive(Debug, DBusError)]
#[zbus(prefix = "org.freedesktop")]
pub enum Failure {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// networkd uses resolved's name for this.
    #[zbus(name = "resolve1.NoSuchLink")]
    NoSuchLink(String),
    #[zbus(name = "network1.AlreadyReloading")]
    AlreadyReloading(String),
    #[zbus(name = "DBus.Error.AccessDenied")]
    AccessDenied(String),
    #[zbus(name = "PolicyKit1.Error.Cancelled")]
    Cancelled(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// polkit could ask a person, but may not or finds nobody.
    NeedsPerson,
    /// The person has not answered yet.
    Waits,
}

/// What does not get any further.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stuck {
    /// networkd does not answer `Reload`.
    Reload,
    /// networkd does not answer `DescribeLink`.
    DescribeLink,
    /// resolved does not read what networkd has written.
    ResolvedMode,
    /// polkit does not answer `CancelCheckAuthorization`.
    Cancel,
}

struct Link {
    name: &'static str,
    link_type: &'static str,
    ssid: Option<&'static str>,
    has_carrier: bool,
    /// The DoT mode that resolved has read for the link.
    mode: String,
}

struct Network {
    path: PathBuf,
    /// Of the file and its drop-ins.
    text: String,
}

pub struct State {
    directories: Directories,
    links: Vec<Link>,
    /// What networkd has loaded.
    networks: Vec<Network>,
    pub answer: Answer,
    /// The person has not answered the questions of this caller yet.
    pub waits_for: Option<String>,
    /// The cancellation IDs of the questions that polkit is asking.
    pub questions: Vec<String>,
    /// Who has asked polkit last.
    pub asked_by: Option<String>,
    pub stuck: Option<Stuck>,
    /// `Reload` fails with these, the last one first.
    pub reload_failures: Vec<Failure>,
    /// That many times, `ResetServerFeatures` is refused.
    pub reset_failures: usize,
    /// What was asked for, in this order.
    pub log: Vec<String>,
}

impl State {
    fn load(&mut self) {
        let mut files = BTreeMap::new();
        for directory in &self.directories.networkd {
            let names = names_in(directory).into_iter();
            for name in names.filter(|name| name.ends_with(".network")) {
                files.entry(name).or_insert(directory);
            }
        }

        self.networks.clear();
        for (name, directory) in files {
            // Like networkd, this ignores links that lead nowhere, or to themselves.
            let Ok(mut text) = fs::read_to_string(directory.join(&name)) else {
                continue;
            };
            let mut drop_ins = BTreeMap::new();
            for directory in &self.directories.networkd {
                let directory = directory.join(format!("{name}.d"));
                let names = names_in(&directory).into_iter();
                for name in names.filter(|name| name.ends_with(".conf")) {
                    let path = directory.join(&name);
                    drop_ins.entry(name).or_insert(path);
                }
            }
            for path in drop_ins.values() {
                text += &fs::read_to_string(path).unwrap_or_default();
            }
            let path = directory.canonicalize().unwrap().join(&name);
            self.networks.push(Network { path, text });
        }
    }

    /// The file that a link uses. `None` if networkd does not manage it.
    fn network(&self, link: &Link) -> Option<&Network> {
        self.networks
            .iter()
            .find(|network| {
                let condition = load_match(&network.text).expect("a file that is loaded");
                condition.matches_name(link.name)
                    && match link.ssid {
                        Some(ssid) => condition.matches_ssid(ssid),
                        None => condition.ssids.is_empty(),
                    }
            })
            .filter(|network| !network.text.contains("Unmanaged=yes"))
    }

    /// The DoT mode that networkd has for a link.
    fn mode(&self, link: &Link) -> Option<String> {
        let text = &self.network(link)?.text;
        let mut modes = text.lines().filter_map(|l| l.strip_prefix("DNSOverTLS="));
        modes.next_back().map(str::to_owned)
    }

    fn link(&self, name: &str) -> &Link {
        let mut links = self.links.iter();
        links.find(|link| link.name == name).expect("a link")
    }

    fn link_at(&self, ifindex: i32) -> Result<&Link, Failure> {
        usize::try_from(ifindex - 1)
            .ok()
            .and_then(|index| self.links.get(index))
            .ok_or_else(|| Failure::NoSuchLink(format!("Link {ifindex} not known")))
    }
}

/// All mocks share one state.
#[derive(Clone)]
pub struct System(Arc<Mutex<State>>);

impl System {
    /// `wlan0`, which is not connected, `eth0`, `tun0`, and `eth1`, whose file must say that
    /// networkd does not manage it. `eth0` is also called `lan`.
    pub fn new(directories: Directories) -> Self {
        let link = |name, link_type, has_carrier| Link {
            name,
            link_type,
            ssid: None,
            has_carrier,
            mode: GLOBAL_MODE.into(),
        };
        let mut state = State {
            directories,
            links: vec![
                link("wlan0", "wlan", false),
                link("eth0", "ether", true),
                link("tun0", "none", true),
                link("eth1", "ether", true),
            ],
            networks: Vec::new(),
            answer: Answer::Yes,
            waits_for: None,
            questions: Vec::new(),
            asked_by: None,
            stuck: None,
            reload_failures: Vec::new(),
            reset_failures: 0,
            log: Vec::new(),
        };
        state.load();
        Self(Arc::new(Mutex::new(state)))
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Connects `wlan0`.
    pub fn join(&self, ssid: &'static str) {
        let mut state = self.state();
        state.links[0].ssid = Some(ssid);
        state.links[0].has_carrier = true;
    }

    /// Disconnects `wlan0`.
    pub fn part(&self) {
        let mut state = self.state();
        state.links[0].ssid = None;
        state.links[0].has_carrier = false;
    }

    /// Takes `wlan0` out of the computer.
    pub fn unplug(&self) {
        self.state().links[0].name = "gone";
    }

    /// Returns once `call` is no longer stuck.
    async fn wait_for(&self, call: Stuck) {
        while self.state().stuck == Some(call) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The text that networkd uses for a link: that of the file and its drop-ins.
    pub fn text(&self, interface: &str) -> String {
        let state = self.state();
        let network = state.network(state.link(interface));
        network.expect("a managed link").text.clone()
    }

    pub fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.state().log)
    }

    /// The same without the questions to polkit.
    pub fn take_systemd_log(&self) -> Vec<String> {
        let mut log = self.take_log();
        log.retain(|entry| !entry.starts_with("system-bus-name"));
        log
    }

    pub async fn start_networkd(&self, bus: &PrivateBus) -> Connection {
        let connection = bus.connect().await;
        let server = connection.object_server();
        let networkd = Networkd(self.clone());
        server
            .at("/org/freedesktop/network1", networkd)
            .await
            .unwrap();
        connection
            .request_name("org.freedesktop.network1")
            .await
            .unwrap();
        connection
    }

    pub async fn start_resolved(&self, bus: &PrivateBus) -> Connection {
        let connection = bus.connect().await;
        let server = connection.object_server();
        let resolved = Resolved(self.clone());
        server
            .at("/org/freedesktop/resolve1", resolved)
            .await
            .unwrap();
        let count = self.state().links.len();
        for index in 0..count {
            let link = ResolvedLink {
                system: self.clone(),
                index,
            };
            server.at(link_path(index), link).await.unwrap();
        }
        connection
            .request_name("org.freedesktop.resolve1")
            .await
            .unwrap();
        connection
    }

    pub async fn start_polkit(&self, bus: &PrivateBus) -> Connection {
        let connection = bus.connect().await;
        let server = connection.object_server();
        let polkit = Polkit(self.clone());
        server
            .at("/org/freedesktop/PolicyKit1/Authority", polkit)
            .await
            .unwrap();
        connection
            .request_name("org.freedesktop.PolicyKit1")
            .await
            .unwrap();
        connection
    }
}

fn link_path(index: usize) -> OwnedObjectPath {
    let path = format!("/org/freedesktop/resolve1/link/_3{}", index + 1);
    path.try_into().unwrap()
}

struct Networkd(System);

#[interface(name = "org.freedesktop.network1.Manager")]
impl Networkd {
    fn get_link_by_name(&self, name: &str) -> Result<(i32, OwnedObjectPath), Failure> {
        let name = if name == "lan" { "eth0" } else { name };
        let state = self.0.state();
        let index = state.links.iter().position(|link| link.name == name);
        let index = index.ok_or_else(|| Failure::NoSuchLink(format!("Link {name} not known")))?;
        Ok((i32::try_from(index).unwrap() + 1, link_path(index)))
    }

    async fn describe_link(&self, ifindex: i32) -> Result<String, Failure> {
        self.0.wait_for(Stuck::DescribeLink).await;
        let state = self.0.state();
        let link = state.link_at(ifindex)?;
        let mut description = json!({
            "Index": ifindex,
            "Name": link.name,
            "Type": link.link_type,
            "AdministrativeState": "unmanaged",
            "CarrierState": if link.has_carrier { "carrier" } else { "no-carrier" },
        });
        if let Some(network) = state.network(link) {
            description["AdministrativeState"] = "configured".into();
            description["NetworkFile"] = network.path.to_str().unwrap().into();
            description["DNSSettings"] = json!([{"LLMNR": "yes", "ConfigSource": "static"}]);
        }
        if let Some(mode) = state.mode(link) {
            let setting = json!({"DNSOverTLS": mode, "ConfigSource": "static"});
            let settings = description["DNSSettings"].as_array_mut().unwrap();
            settings.push(setting);
        }
        Ok(description.to_string())
    }

    async fn reload(&self) -> Result<(), Failure> {
        self.0.state().log.push("reload".into());
        self.0.wait_for(Stuck::Reload).await;
        let mut state = self.0.state();
        if let Some(failure) = state.reload_failures.pop() {
            return Err(failure);
        }
        state.load();
        Ok(())
    }
}

struct Resolved(System);

#[interface(name = "org.freedesktop.resolve1.Manager")]
impl Resolved {
    fn get_link(&self, ifindex: i32) -> Result<OwnedObjectPath, Failure> {
        self.0.state().link_at(ifindex)?;
        Ok(link_path(usize::try_from(ifindex - 1).unwrap()))
    }

    fn reset_server_features(&self) -> Result<(), Failure> {
        let mut state = self.0.state();
        if state.reset_failures > 0 {
            state.reset_failures -= 1;
            return Err(Failure::AccessDenied("Access denied".into()));
        }
        let modes: Vec<_> = state.links[..2]
            .iter()
            .map(|link| format!("{}={}", link.name, link.mode))
            .collect();
        state.log.push(format!("reset with {}", modes.join(" ")));
        Ok(())
    }

    #[zbus(property, name = "DNSOverTLS")]
    fn dns_over_tls(&self) -> String {
        GLOBAL_MODE.into()
    }
}

struct ResolvedLink {
    system: System,
    index: usize,
}

#[interface(name = "org.freedesktop.resolve1.Link")]
impl ResolvedLink {
    /// resolved reads what networkd has written only after the first time it is asked.
    #[zbus(property, name = "DNSOverTLS")]
    fn dns_over_tls(&self) -> String {
        let mut state = self.system.state();
        if state.stuck == Some(Stuck::ResolvedMode) {
            return state.links[self.index].mode.clone();
        }
        let next = state.mode(&state.links[self.index]);
        let next = next.unwrap_or_else(|| GLOBAL_MODE.into());
        std::mem::replace(&mut state.links[self.index].mode, next)
    }
}

struct Polkit(System);

#[interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Polkit {
    async fn check_authorization(
        &self,
        subject: (String, HashMap<String, OwnedVariant>),
        action: &str,
        details: HashMap<String, String>,
        flags: u32,
        cancellation_id: &str,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(bool, bool, HashMap<String, String>), Failure> {
        let (kind, subject) = subject;
        let name: &str = subject["name"].downcast_ref().unwrap();
        {
            let mut state = self.0.state();
            state.questions.push(cancellation_id.into());
            state.asked_by = call.sender().map(ToString::to_string);
            state.log.push(format!(
                "{kind} {name} wants {action}, flags {flags}, {} details, may cancel: {}",
                details.len(),
                !cancellation_id.is_empty(),
            ));
        }
        loop {
            {
                let mut state = self.0.state();
                let mut questions = state.questions.iter();
                let Some(question) = questions.position(|id| id == cancellation_id) else {
                    return Err(Failure::Cancelled("Cancelled".into()));
                };
                let answer = state.answer;
                if answer != Answer::Waits && state.waits_for.as_deref() != Some(name) {
                    state.questions.remove(question);
                    let is_challenge = answer == Answer::NeedsPerson;
                    return Ok((answer == Answer::Yes, is_challenge, HashMap::new()));
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn cancel_check_authorization(&self, cancellation_id: &str) {
        self.0.wait_for(Stuck::Cancel).await;
        assert!(!cancellation_id.is_empty());
        let mut state = self.0.state();
        state.questions.retain(|id| id != cancellation_id);
        state.log.push("cancel".into());
    }
}
