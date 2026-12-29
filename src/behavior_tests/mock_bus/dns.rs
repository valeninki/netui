//! A mock of one Wi-Fi or Ethernet link, [`IFINDEX`], as systemd 262 sets it up across networkd
//! and resolved: its `.network` file, addresses, DNS servers and DNS-over-TLS mode. A second link
//! can have DNS servers.
//!
//! What the link uses follows from the network that the mock iwd has joined, and from the
//! profiles that the mock helper has put into use.
//!
//! Methods, signatures, error names and the order of the checks follow
//! `src/resolve/resolved-link-bus.c`, `src/network/networkd-json.c` and
//! `src/shared/bus-polkit.c`. What resolved remembers about its DNS servers follows
//! `src/resolve/resolved-dns-server.c`. Serves only this part of networkd, so it cannot be
//! used together with `MockNetworkd`.

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    net::Ipv4Addr,
    os::unix::fs::symlink,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use netui_helper::{DnsOverTlsMode, InterfaceName, Link, Profile, Ssid, file, store};
use serde_json::json;
use zbus::{
    Connection, Message, ObjectPath, OwnedObjectPath, Variant, fdo::DBusProxy, message::Flags,
};

use super::{Failure, PrivateBus, daemon, serve_on};

/// `wlan3`, the adapter of the mock iwd's station 3, or `eth0`.
pub const IFINDEX: i32 = 3;
const LINK_PATH: &str = "/org/freedesktop/resolve1/link/_33";
/// `wlan4`.
const OTHER_IFINDEX: i32 = 4;
const OTHER_LINK_PATH: &str = "/org/freedesktop/resolve1/link/_34";
/// The DNS server that every network offers over DHCP.
const SERVER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);
/// The user's own file.
pub const OWN_FILE: &str = "/etc/systemd/network/20-wifi.network";
const AF_INET: i32 = 2;

/// A DNS server that someone sets with `resolvectl`, and one that is in the profile `EVERYTHING`.
pub const OTHER_SERVER: &[Ipv4Addr] = &[Ipv4Addr::new(10, 0, 0, 53)];
pub const PROFILE_SERVER: &[Ipv4Addr] = &[Ipv4Addr::new(9, 9, 9, 9)];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Polkit {
    Allows,
    /// The person refuses, or polkit is not running. systemd answers the same.
    Denies,
    HasNoAgent,
    /// The person never answers.
    Waits,
}

#[derive(Clone)]
pub struct Setup {
    /// For resolved's own calls. The helper has another one.
    pub polkit: Polkit,
    /// How long resolved waits for polkit. That is the default of sd-bus.
    pub polkit_limit: Duration,
    /// Whether the link is `eth0`, whatever the mock iwd has joined.
    pub ethernet: bool,
    /// For `eth0`.
    pub has_cable: bool,
    /// Whether networkd manages the link.
    pub managed: bool,
    /// networkd manages the link only while it is connected to this network.
    pub managed_only_on: Option<&'static str>,
    pub resolved_runs: bool,
    pub networkd_runs: bool,
    /// A file that networkd uses in place of every profile, because it sorts earlier.
    pub earlier_file: Option<&'static str>,
    /// `ConfigState` of an address and a gateway that a profile sets.
    pub address_state: &'static str,
    /// How long resolved takes to read what networkd wrote. `None` if it never does.
    pub handover: Option<Duration>,
    /// networkd takes over the link this long after resolved has accepted a mode.
    pub takeover: Option<Duration>,
    /// resolved accepts a mode, but goes on with the one it has.
    pub ignores_modes: bool,
    /// resolved ends when it is told the next mode, and starts again. `Some(true)` if it has taken
    /// the mode before that.
    pub crashes: Option<bool>,
    /// How many times the mode cannot be read after resolved has accepted the next one.
    pub unreadable_after_mode: usize,
    /// The answer to `ResetServerFeatures`, which is a polkit action of its own.
    pub reset_polkit: Polkit,
    /// When DHCP starts to give out a DNS server. `None` if it never does.
    pub servers_after: Option<Duration>,
    /// The user's file has the same DNS server, so the link keeps it between networks.
    pub static_server: bool,
    pub default_route: bool,
    /// `DNSOverTLS=` in `resolved.conf`.
    pub global_mode: &'static str,
    /// The index that resolved gives for a DNS server in `resolved.conf`, if there is one.
    pub global_server: Option<i32>,
    /// `None` if resolved is too old to know delegates.
    pub delegates: Option<usize>,
    /// The indexes with the domain `~.`: 0 for `resolved.conf`, or those of links.
    pub every_name: &'static [i32],
    pub delegates_claim_every_name: bool,
    /// The mode of `wlan4`, if that has a DNS server.
    pub other_link: Option<&'static str>,
    pub resolv_conf: &'static str,
    /// DNS servers that someone has set with `resolvectl dns`, which goes to networkd. They
    /// replace all others of a link that networkd manages.
    pub runtime_servers: Option<&'static [Ipv4Addr]>,
    /// A mode that someone has set with `resolvectl dnsovertls`, which goes to networkd.
    pub runtime_mode: Option<&'static str>,
    /// Whether networkd says where each DNS server and mode comes from (`ConfigSource`).
    pub says_sources: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            polkit: Polkit::Allows,
            polkit_limit: Duration::from_secs(25),
            ethernet: false,
            has_cable: true,
            managed: true,
            managed_only_on: None,
            resolved_runs: true,
            networkd_runs: true,
            earlier_file: None,
            address_state: "configured",
            handover: Some(Duration::from_millis(100)),
            takeover: None,
            ignores_modes: false,
            crashes: None,
            unreadable_after_mode: 0,
            reset_polkit: Polkit::Allows,
            servers_after: Some(Duration::ZERO),
            static_server: false,
            default_route: true,
            global_mode: "opportunistic",
            global_server: None,
            delegates: Some(0),
            every_name: &[],
            delegates_claim_every_name: false,
            other_link: None,
            resolv_conf: "stub",
            runtime_servers: None,
            runtime_mode: None,
            says_sources: true,
        }
    }
}

/// Shared with the mock helper.
pub(super) struct State {
    setup: Setup,
    /// The network that iwd has joined.
    joined: Box<dyn Fn() -> Option<&'static str> + Send>,
    /// What resolved was told over D-Bus. Empty if nothing is set.
    mode: String,
    /// What the helper has put into use, by network, and when.
    profiles: HashMap<String, (Profile, Instant)>,
    /// Where the helper writes the files of these profiles.
    files: PathBuf,
    /// The DNS servers and the mode of the link that resolved last knew of.
    known: (Vec<Ipv4Addr>, String),
    /// The DNS servers that resolved has used without TLS, and goes on using like that.
    plain: BTreeSet<Ipv4Addr>,
    started: Instant,
    /// How many times the mode still cannot be read.
    unreadable: usize,
    calls: Vec<String>,
    /// The calls that set a mode and wait for a password.
    questions: Vec<(Connection, Message)>,
    /// Whether resolved ends before it answers.
    is_crashing: bool,
    /// Of the bus.
    address: String,
}

impl State {
    /// On Ethernet, a cable counts as a network without a name.
    pub(super) fn joined(&self) -> Option<&'static str> {
        if self.setup.ethernet {
            return self.setup.has_cable.then_some("");
        }
        (self.joined)()
    }

    pub(super) fn interface(&self) -> &'static str {
        if self.setup.ethernet { "eth0" } else { "wlan3" }
    }

    /// The network that networkd looks for a profile of.
    fn network(&self) -> Option<&'static str> {
        if self.setup.ethernet {
            Some("")
        } else {
            self.joined()
        }
    }

    fn is_managed(&self) -> bool {
        self.setup.managed
            && self
                .setup
                .managed_only_on
                .is_none_or(|ssid| self.joined() == Some(ssid))
    }

    /// The profile that networkd uses.
    fn profile(&self) -> Option<&(Profile, Instant)> {
        if !self.is_managed() || self.setup.earlier_file.is_some() {
            return None;
        }
        self.profiles.get(self.network()?)
    }

    /// Whether resolved has not read yet that networkd uses a profile.
    fn is_behind(&self) -> bool {
        self.profile().is_some_and(|(_, since)| {
            let handover = self.setup.handover;
            handover.is_none_or(|handover| since.elapsed() < handover)
        })
    }

    /// networkd writes the servers and the mode into one file, and resolved reads both at once
    /// (`link_read_settings`). So it never has the server of one network with the mode of
    /// another.
    fn settings(&self) -> (Vec<Ipv4Addr>, String) {
        if self.is_behind() {
            return self.known.clone();
        }
        let profile = self.profile().map(|(profile, _)| profile);
        let mode = match profile {
            Some(profile) => profile.dns_over_tls.resolved_mode(),
            None if self.is_managed() => "",
            None => self.mode.as_str(),
        };
        // What networkd was told at run time outranks every file.
        let runtime = self
            .is_managed()
            .then_some(self.setup.runtime_mode)
            .flatten();
        let mode = runtime.unwrap_or(mode);
        let own = profile.map_or(&[][..], |profile| profile.dns_servers.as_slice());
        let after = self.setup.servers_after;
        let has_lease =
            self.joined().is_some() && after.is_some_and(|after| self.started.elapsed() >= after);
        let runtime = self
            .is_managed()
            .then_some(self.setup.runtime_servers)
            .flatten();
        let servers = if let Some(runtime) = runtime {
            runtime.to_vec()
        } else if !own.is_empty() {
            own.to_vec()
        } else if has_lease || self.setup.static_server {
            vec![SERVER]
        } else {
            Vec::new()
        };
        (servers, mode.into())
    }

    fn in_use(&self) -> String {
        let (_, mode) = self.settings();
        if mode.is_empty() {
            self.setup.global_mode.into()
        } else {
            mode
        }
    }

    fn servers(&self) -> Vec<Ipv4Addr> {
        self.settings().0
    }

    /// Something is looked up at once. If the mode allows plain DNS, that is what resolved ends
    /// up with. It forgets servers that the link does not have any more.
    fn look_up(&mut self) {
        self.known = self.settings();
        let servers = self.servers();
        self.plain.retain(|server| servers.contains(server));
        if self.in_use() != "yes" {
            self.plain.extend(servers);
        }
    }

    /// resolved takes a mode, once polkit has allowed it.
    fn accept(&mut self, mode: &str) {
        if self.mode != mode && !self.setup.ignores_modes {
            self.mode = mode.into();
            // resolved builds the link's scope again, and starts over with its servers.
            self.forget_features();
        }
    }

    /// resolved starts over with every DNS server.
    pub(super) fn forget_features(&mut self) {
        self.plain.clear();
        self.look_up();
    }

    /// Puts a kept profile into use, or takes it out of use, with the files that the helper writes.
    /// Returns the previous one.
    pub(super) fn set_profile(&mut self, ssid: &str, profile: Option<Profile>) -> Option<Profile> {
        self.look_up();
        let before = match profile {
            Some(profile) => {
                self.write_files(ssid, &profile);
                self.profiles.insert(ssid.into(), (profile, Instant::now()))
            }
            None => {
                self.remove_files(self.interface(), ssid);
                self.profiles.remove(ssid)
            }
        };
        self.look_up();
        before.map(|(profile, _)| profile)
    }

    /// The files of the real helper: the file that networkd reads leads to the version in use,
    /// which holds the profile and a link to the user's own file, which is not there.
    fn write_files(&self, ssid: &str, profile: &Profile) {
        self.remove_files(self.interface(), ssid);
        let link = link_on(self.interface(), ssid);
        let name = store::file_name(&link);
        let directory = self.files.join(format!("{name}.d"));
        std::fs::create_dir_all(&directory).expect("directory");
        let base = file::Base {
            dhcp: file::Dhcp::Yes,
            route_metric: None,
        };
        let text = file::write(&link, profile, base);
        std::fs::write(directory.join("99-netui.conf"), text).expect("file");
        symlink("base-missing", directory.join("base")).expect("link");
        symlink(format!("{name}.d/base"), self.files.join(name)).expect("link");
    }

    fn remove_files(&self, interface: &str, ssid: &str) {
        let name = file_on(interface, ssid);
        let _ = std::fs::remove_file(self.files.join(&name));
        let _ = std::fs::remove_dir_all(self.files.join(format!("{name}.d")));
    }

    fn write_swap(&self, ssid: &str) {
        let name = profile_file(ssid);
        let swap = self.files.join(format!("{name}.d.swap"));
        std::fs::create_dir_all(&swap).expect("directory");
        std::fs::write(swap.join("not-kept"), "").expect("file");
    }

    /// The profile that was put into use is on trial, as long as it is not kept.
    pub(super) fn mark_on_trial(&self, ssid: &str) {
        let name = profile_file(ssid);
        let _ = std::fs::write(self.files.join(format!("{name}.d")).join("not-kept"), "");
    }

    pub(super) fn mark_kept(&self, ssid: &str) {
        let name = profile_file(ssid);
        let _ = std::fs::remove_file(self.files.join(format!("{name}.d")).join("not-kept"));
    }

    /// Takes the profile of a network out of use, also on an interface that this is not about.
    pub(super) fn remove_profile(&mut self, interface: &str, ssid: &str) {
        if interface == self.interface() {
            self.set_profile(ssid, None);
            self.forget_features();
        } else {
            self.remove_files(interface, ssid);
        }
    }

    pub(super) fn handover(&self) -> Option<Duration> {
        self.setup.handover
    }

    fn describe(&self) -> String {
        let link_type = if self.setup.ethernet { "ether" } else { "wlan" };
        let mut description =
            json!({"Index": IFINDEX, "Name": self.interface(), "Type": link_type});
        if let Some(ssid) = self.joined()
            && !self.setup.ethernet
        {
            description["SSID"] = ssid.into();
        }
        if !self.is_managed() {
            return description.to_string();
        }
        let profile = self.profile().map(|(profile, _)| profile);
        description["NetworkFile"] = match (profile, self.setup.earlier_file) {
            (_, Some(file)) => file.into(),
            (Some(_), None) => {
                let file = profile_file(self.network().expect("a network"));
                format!("/run/systemd/network/{file}").into()
            }
            (None, None) => OWN_FILE.into(),
        };
        let (address, prefix, gateway, state) = match profile.and_then(|profile| profile.address) {
            Some(address) => (
                address.address(),
                address.prefix(),
                address.gateway(),
                self.setup.address_state,
            ),
            None => (
                [192, 0, 2, 99].into(),
                24,
                [192, 0, 2, 1].into(),
                "configured",
            ),
        };
        self.describe_dns(&mut description, profile);
        if self.joined().is_some() {
            description["Addresses"] = json!([{
                "Family": AF_INET, "AddressString": address.to_string(),
                "PrefixLength": prefix, "ConfigState": state,
            }]);
            description["Routes"] = json!([{
                "Family": AF_INET, "DestinationString": "0.0.0.0",
                "DestinationPrefixLength": 0, "GatewayString": gateway.to_string(),
                "ConfigState": state,
            }]);
        }
        description.to_string()
    }
}

impl State {
    /// `DNS` and `DNSSettings` of a link that networkd manages, as in `dns_append_json` and
    /// `dns_misc_append_json` of `networkd-json.c`. Everything that was set at run time is
    /// `runtime`, and replaces the rest. A server list that is empty has no key.
    fn describe_dns(&self, description: &mut serde_json::Value, profile: Option<&Profile>) {
        let setup = &self.setup;
        let with_source = |mut entry: serde_json::Value, source: &str| {
            if setup.says_sources {
                entry["ConfigSource"] = source.into();
            }
            entry
        };

        let (name, servers) = match (setup.runtime_servers, profile) {
            (Some(servers), _) => ("runtime", servers.to_vec()),
            (None, Some(profile)) if !profile.dns_servers.as_slice().is_empty() => {
                ("static", profile.dns_servers.as_slice().to_vec())
            }
            _ => ("DHCPv4", self.servers()),
        };
        let servers: Vec<_> = servers
            .iter()
            .map(|server| {
                let entry = json!({
                    "Family": AF_INET,
                    "Address": server.octets(),
                    "AddressString": server.to_string(),
                });
                with_source(entry, name)
            })
            .collect();
        if !servers.is_empty() {
            description["DNS"] = servers.into();
        }

        // networkd lists other settings next to the mode.
        let mut settings = vec![with_source(json!({"LLMNR": "yes"}), "static")];
        match (
            setup.runtime_mode,
            profile.map(|profile| profile.dns_over_tls),
        ) {
            (Some(mode), _) => {
                settings.push(with_source(json!({"DNSOverTLS": mode}), "runtime"));
            }
            (None, Some(mode)) if mode != DnsOverTlsMode::Default => {
                let mode = json!({"DNSOverTLS": mode.resolved_mode()});
                settings.push(with_source(mode, "static"));
            }
            _ => {}
        }
        description["DNSSettings"] = settings.into();
    }
}

pub struct RunningDns(Arc<Mutex<State>>);

impl RunningDns {
    pub(super) fn state(&self) -> Arc<Mutex<State>> {
        self.0.clone()
    }

    /// The same mock, for another thread.
    pub fn probe(&self) -> Self {
        Self(self.0.clone())
    }

    /// The attempts to set a mode, as `<service> <mode>`, and to reset the server features.
    pub fn calls(&self) -> Vec<String> {
        lock(&self.0).calls.clone()
    }

    pub fn set_polkit(&self, polkit: Polkit) {
        lock(&self.0).setup.polkit = polkit;
    }

    /// Someone types the password for every mode that waits for one. Returns how many modes this
    /// has set.
    ///
    /// polkit drops a question once the caller has left the bus, see
    /// `polkit_backend_interactive_authority_system_bus_name_owner_changed` there.
    pub async fn type_password(&self) -> usize {
        let questions = std::mem::take(&mut lock(&self.0).questions);
        let mut count = 0;
        for (connection, call) in questions {
            let header = call.header();
            let caller = header.sender().expect("a caller").to_owned();
            let bus = DBusProxy::new(&connection).await.expect("the bus");
            if !bus.name_has_owner(caller.into()).await.expect("an answer") {
                continue;
            }
            let (_, mode): (i32, String) = call.body().deserialize().expect("a mode");
            lock(&self.0).accept(&mode);
            connection.reply(&header, &()).await.expect("a reply");
            count += 1;
        }
        count
    }

    pub fn change(&self, change: impl FnOnce(&mut Setup)) {
        let mut state = lock(&self.0);
        state.look_up();
        change(&mut state.setup);
        state.look_up();
    }

    /// The mode can be read again.
    pub fn fix(&self) {
        lock(&self.0).unreadable = 0;
    }

    /// What networkd says about the link.
    pub(super) fn description(&self) -> String {
        lock(&self.0).describe()
    }

    pub fn mode_in_use(&self) -> String {
        lock(&self.0).in_use()
    }

    /// The profile that the helper has put into use for a network, kept or not. The name of
    /// `eth0` is empty.
    pub fn profile_of(&self, ssid: &str) -> Option<Profile> {
        let state = lock(&self.0);
        state.profiles.get(ssid).map(|(profile, _)| profile.clone())
    }

    /// A kept profile that is in use before netui starts, as if somebody else had kept it. The
    /// name of `eth0` is empty.
    pub fn keep_before_start(&self, ssid: &str, profile: Profile) {
        lock(&self.0).set_profile(ssid, Some(profile));
    }

    /// The version that was undone is left in `.swap` until networkd has loaded the files.
    pub fn leave_swap(&self, ssid: &str) {
        lock(&self.0).write_swap(ssid);
    }

    /// The last change to the profile is not kept, as left by a crash or by another netui.
    pub fn leave_on_trial(&self, ssid: &str) {
        lock(&self.0).mark_on_trial(ssid);
    }

    /// Whether a lookup can leave the machine without TLS.
    pub fn sends_plain_queries(&self) -> bool {
        let mut state = lock(&self.0);
        state.look_up();
        let setup = &state.setup;
        let uses_global = setup.global_server.is_some()
            || setup.delegates.is_some_and(|delegates| delegates > 0)
            || state.servers().is_empty()
            || !setup.default_route;
        !state.plain.is_empty()
            || state.in_use() != "yes"
            || uses_global && setup.global_mode != "yes"
            || setup.other_link.is_some_and(|mode| mode != "yes")
            || !["stub", "static"].contains(&setup.resolv_conf)
    }
}

/// The name of the file for a network on `wlan3`, or for `eth0`.
fn profile_file(ssid: &str) -> String {
    file_on(if ssid.is_empty() { "eth0" } else { "wlan3" }, ssid)
}

/// The name of the file for a network on `interface`. The name of Ethernet is empty.
pub fn file_on(interface: &str, ssid: &str) -> String {
    store::file_name(&link_on(interface, ssid))
}

/// The link of a network on `interface`. The name of Ethernet is empty.
pub fn link_on(interface: &str, ssid: &str) -> Link {
    let interface = InterfaceName::new(interface).expect("interface name");
    if ssid.is_empty() {
        Link::Ethernet { interface }
    } else {
        Link::Wifi {
            interface,
            ssid: Ssid::new(ssid.as_bytes()).expect("SSID"),
        }
    }
}

pub(super) fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("mock DNS state")
}

pub struct MockDns;

impl MockDns {
    /// `joined` tells which network the link is connected to.
    pub async fn start(
        bus: &PrivateBus,
        setup: Setup,
        joined: impl Fn() -> Option<&'static str> + Send + 'static,
    ) -> RunningDns {
        let runs = [
            ("org.freedesktop.resolve1", setup.resolved_runs),
            ("org.freedesktop.network1", setup.networkd_runs),
        ];
        let state = Arc::new(Mutex::new(State {
            setup,
            joined: Box::new(joined),
            mode: String::new(),
            profiles: HashMap::new(),
            files: bus.directory.join("run"),
            known: (Vec::new(), String::new()),
            plain: BTreeSet::new(),
            started: Instant::now(),
            unreadable: 0,
            calls: Vec::new(),
            questions: Vec::new(),
            is_crashing: false,
            address: bus.address.clone(),
        }));
        for (service, _) in runs.into_iter().filter(|(_, runs)| *runs) {
            serve(service, state.clone()).await;
        }
        RunningDns(state)
    }
}

/// Boxed, because [`dispatch`] calls it again after a crash.
fn serve(
    service: &'static str,
    state: Arc<Mutex<State>>,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        let address = lock(&state).address.clone();
        let connection = daemon::connect(&address).await;
        serve_on(&connection, service, move |connection, call| {
            dispatch(connection, call, service, state.clone())
        })
        .await;
    })
}

async fn dispatch(
    connection: Connection,
    call: Message,
    service: &'static str,
    state: Arc<Mutex<State>>,
) -> zbus::Result<()> {
    let header = call.header();
    let path = header.path().map(|p| p.as_str()).unwrap_or_default();
    let interface = header.interface().map(|i| i.as_str()).unwrap_or_default();
    let member = header.member().map(|m| m.as_str()).unwrap_or_default();
    let is_resolved = service == "org.freedesktop.resolve1";
    let is_manager = path == format!("/{}", service.replace('.', "/"))
        && interface == format!("{service}.Manager");

    let failure = match member {
        "DescribeLink" if is_manager && !is_resolved => match call.body().deserialize()? {
            IFINDEX => {
                let description = lock(&state).describe();
                return connection.reply(&header, &description).await;
            }
            ifindex => Failure(
                "org.freedesktop.DBus.Error.InvalidArgs",
                format!("Link {ifindex} not known"),
            ),
        },
        "SetLinkDNSOverTLS" if is_manager && !is_resolved => {
            // It would outrank the profile. The tests look for this.
            lock(&state).calls.push("networkd was told a mode".into());
            Failure("org.freedesktop.DBus.Error.AccessDenied", String::new())
        }
        "SetLinkDNSOverTLS" if is_manager => {
            let (ifindex, mode): (i32, String) = call.body().deserialize()?;
            match set(&call, ifindex, &mode, &state) {
                Some(Ok(())) => {
                    connection.reply(&header, &()).await?;
                    return follow_up(&state).await;
                }
                Some(Err(failure)) => failure,
                None if std::mem::take(&mut lock(&state).is_crashing) => {
                    // The next one is there at once. The bus answers for the one that is gone.
                    serve(service, state).await;
                    return connection.close().await;
                }
                None => {
                    let question = (connection.clone(), call.clone());
                    lock(&state).questions.push(question);
                    if !gives_up(&call, &state).await {
                        return Ok(());
                    }
                    no_answer_from_polkit()
                }
            }
        }
        "GetLink" if is_manager && is_resolved => match call.body().deserialize()? {
            IFINDEX => {
                let path = ObjectPath::try_from(LINK_PATH)?;
                return connection.reply(&header, &path).await;
            }
            OTHER_IFINDEX if lock(&state).setup.other_link.is_some() => {
                let path = ObjectPath::try_from(OTHER_LINK_PATH)?;
                return connection.reply(&header, &path).await;
            }
            ifindex => no_such_link(ifindex),
        },
        "ResetServerFeatures" if is_manager && is_resolved => match reset(&call, &state) {
            Some(Ok(())) => return connection.reply(&header, &()).await,
            Some(Err(failure)) => failure,
            None => {
                let limit = lock(&state).setup.polkit_limit;
                tokio::time::sleep(limit).await;
                no_answer_from_polkit()
            }
        },
        "ListDelegates" if is_manager && is_resolved && lock(&state).setup.delegates.is_some() => {
            let count = lock(&state).setup.delegates.unwrap_or_default();
            let delegate = |number| {
                let path = format!("/org/freedesktop/resolve1/dns_delegate/d{number}");
                Ok((format!("d{number}"), OwnedObjectPath::try_from(path)?))
            };
            let delegates: zbus::Result<Vec<_>> = (0..count).map(delegate).collect();
            return connection.reply(&header, &delegates?).await;
        }
        "Get" if is_resolved && interface == "org.freedesktop.DBus.Properties" => {
            let (interface, name): (String, String) = call.body().deserialize()?;
            lock(&state).look_up();
            if name == "DNSOverTLS" && lock(&state).unreadable > 0 {
                lock(&state).unreadable -= 1;
                Failure("org.freedesktop.DBus.Error.Failed", "Cannot read".into())
            } else {
                let value = property(&lock(&state), path, &interface, &name);
                return connection.reply(&header, &value).await;
            }
        }
        _ => Failure(
            "org.freedesktop.DBus.Error.UnknownMethod",
            format!("Unknown method {member} or interface {interface}."),
        ),
    };

    connection.reply_error(&header, failure.0, &failure.1).await
}

fn property(state: &State, path: &str, interface: &str, name: &str) -> Variant<'static> {
    let setup = &state.setup;
    let own = state.servers();
    let other = Vec::from_iter(setup.other_link.map(|_| SERVER));
    let on_link = |servers: Vec<Ipv4Addr>| {
        let servers = servers.into_iter();
        let servers = servers.map(|server| (AF_INET, server.octets().to_vec()));
        servers.collect::<Vec<_>>()
    };
    let object = interface.strip_prefix("org.freedesktop.resolve1.");
    match (path, object, name) {
        ("/org/freedesktop/resolve1", Some("Manager"), "DNSOverTLS") => setup.global_mode.into(),
        ("/org/freedesktop/resolve1", Some("Manager"), "ResolvConfMode") => {
            setup.resolv_conf.into()
        }
        ("/org/freedesktop/resolve1", Some("Manager"), "Domains") => {
            // Only `.` covers every name.
            let mut domains = vec![(0, "corp.example".to_owned(), true)];
            let claimed = setup.every_name.iter();
            domains.extend(claimed.map(|ifindex| (*ifindex, ".".to_owned(), true)));
            domains.into()
        }
        (_, Some("DnsDelegate"), "Domains") => {
            let claims = setup.delegates_claim_every_name;
            let domain = if claims { "." } else { "corp.example" };
            vec![(domain.to_owned(), true)].into()
        }
        ("/org/freedesktop/resolve1", Some("Manager"), "DNS") => {
            let mut servers = Vec::from_iter(setup.global_server);
            servers.extend(vec![IFINDEX; own.len()]);
            servers.extend(vec![OTHER_IFINDEX; other.len()]);
            let server = |ifindex| (ifindex, AF_INET, SERVER.octets().to_vec());
            servers.into_iter().map(server).collect::<Vec<_>>().into()
        }
        (LINK_PATH, Some("Link"), "DNSOverTLS") => state.in_use().into(),
        (LINK_PATH, Some("Link"), "DNS") => on_link(own).into(),
        (LINK_PATH, Some("Link"), "DefaultRoute") => {
            (!own.is_empty() && setup.default_route).into()
        }
        (OTHER_LINK_PATH, Some("Link"), "DNSOverTLS") => {
            setup.other_link.expect("a second link").into()
        }
        (OTHER_LINK_PATH, Some("Link"), "DNS") => on_link(other).into(),
        _ => panic!("netui read {name} of {interface} at {path}"),
    }
}

fn no_such_link(ifindex: i32) -> Failure {
    Failure(
        "org.freedesktop.resolve1.NoSuchLink",
        format!("Link {ifindex} not known"),
    )
}

/// `None` if there is no answer.
fn set(
    call: &Message,
    ifindex: i32,
    mode: &str,
    state: &Mutex<State>,
) -> Option<Result<(), Failure>> {
    let mut state = lock(state);
    let flags = call.primary_header().flags();
    let activates = if flags.contains(Flags::NO_AUTO_START) {
        ""
    } else {
        " and may start it"
    };
    state.calls.push(format!("resolved {mode:?}{activates}"));

    if ifindex != IFINDEX {
        return Some(Err(no_such_link(ifindex)));
    }
    if state.is_managed() {
        return Some(Err(Failure(
            "org.freedesktop.resolve1.LinkBusy",
            "Link wlan3 is managed.".into(),
        )));
    }
    if !["", "no", "opportunistic", "yes"].contains(&mode) {
        return Some(Err(Failure(
            "org.freedesktop.DBus.Error.InvalidArgs",
            format!("Invalid DNSOverTLS setting: {mode}"),
        )));
    }
    let answer = ask_polkit(state.setup.polkit, call);
    if matches!(answer, Some(Ok(()))) {
        let crashes = state.setup.crashes.take();
        if crashes != Some(false) {
            state.accept(mode);
        }
        if crashes.is_some() {
            state.is_crashing = true;
            return None;
        }
        state.unreadable = std::mem::take(&mut state.setup.unreadable_after_mode);
    }
    answer
}

/// `None` if there is no answer.
fn reset(call: &Message, state: &Mutex<State>) -> Option<Result<(), Failure>> {
    let mut state = lock(state);
    state.calls.push("resolved reset".into());
    let answer = ask_polkit(state.setup.reset_polkit, call);
    if matches!(answer, Some(Ok(()))) {
        state.forget_features();
    }
    answer
}

/// `None` if there is no answer.
pub(super) fn ask_polkit(polkit: Polkit, call: &Message) -> Option<Result<(), Failure>> {
    let may_ask = call
        .primary_header()
        .flags()
        .contains(Flags::ALLOW_INTERACTIVE_AUTH);
    match polkit {
        Polkit::Denies => Some(Err(Failure(
            "org.freedesktop.DBus.Error.AccessDenied",
            "Access denied".into(),
        ))),
        Polkit::Waits if may_ask => None,
        Polkit::Allows if may_ask => Some(Ok(())),
        _ => Some(Err(Failure(
            "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
            "Access denied as the requested operation requires interactive authentication. \
             However, interactive authentication has not been enabled by the calling program."
                .into(),
        ))),
    }
}

/// Waits for the password for `call` as long as resolved does. Returns whether nobody has typed it.
async fn gives_up(call: &Message, state: &Mutex<State>) -> bool {
    let limit = lock(state).setup.polkit_limit;
    tokio::time::sleep(limit).await;
    let mut state = lock(state);
    let before = state.questions.len();
    let id = |call: &Message| {
        let sender = call.header().sender().map(ToString::to_string);
        (sender, call.primary_header().serial_num())
    };
    state.questions.retain(|(_, other)| id(other) != id(call));
    state.questions.len() < before
}

/// What sd-bus says after its time limit. resolved passes it on.
fn no_answer_from_polkit() -> Failure {
    Failure(
        "org.freedesktop.DBus.Error.NoReply",
        "Method call timed out".into(),
    )
}

/// What happens after the reply to a mode that was accepted.
async fn follow_up(state: &Mutex<State>) -> zbus::Result<()> {
    let takeover = lock(state).setup.takeover;
    if let Some(delay) = takeover {
        tokio::time::sleep(delay).await;
        let mut state = lock(state);
        state.setup.managed = true;
        state.mode.clear();
        state.forget_features();
    }
    Ok(())
}
