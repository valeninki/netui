//! netui with a mock iwd, networkd, resolved and `netui-helper` on a private bus, driven by
//! keys. Whatever a test is about, [`Session::until_action_ends`] checks what netui must never
//! get wrong.

use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent};
use netui_helper::{DnsServers, Profile, StaticAddress};
use ratatui::{Terminal, backend::TestBackend};

use super::{
    ethernet, list_networks,
    mock_bus::{
        PrivateBus,
        dns::{MockDns, RunningDns, Setup},
        helper::{MockHelper, RunningHelper, Script},
        iwd::{MockIwd, Network, RunningIwd, network, station},
    },
};
use crate::{
    Netui,
    app::{ConfigField, InputMode},
    backend::{
        DnsOverTlsMode,
        bus::{Bus, Timeouts},
        detect_wifi_backend, stored,
    },
    event::{BackendEvent, Effect, KeepQuestion},
    model::{Ipv4Method, NetworkInterface, WifiNetwork},
    render,
};

pub const TIMEOUTS: Timeouts = Timeouts {
    call: Duration::from_millis(500),
    join: Duration::from_secs(5),
    authorize: Duration::from_millis(500),
    cancel: Duration::from_millis(500),
    settle: Duration::from_millis(200),
    check: Duration::from_millis(1500),
    keep: Duration::from_millis(1000),
    exit: Duration::from_millis(1500),
};

/// Longer than anything here takes, so that a test fails instead of hanging.
const PATIENCE: Duration = Duration::from_secs(10);

/// What to type into the editor.
#[derive(Clone, Copy)]
pub struct Settings {
    /// With the prefix, and the gateway.
    pub address: Option<(&'static str, &'static str)>,
    pub dns_servers: &'static str,
    pub dns_over_tls: DnsOverTlsMode,
}

/// Leaves everything to the user's own files.
pub const DEFAULTS: Settings = Settings {
    address: None,
    dns_servers: "",
    dns_over_tls: DnsOverTlsMode::Default,
};

pub const STRICT: Settings = Settings {
    dns_over_tls: DnsOverTlsMode::Strict,
    ..DEFAULTS
};

/// Every field, with a gateway that answers.
pub const EVERYTHING: Settings = Settings {
    address: Some(("192.0.2.10/24", "192.0.2.1")),
    dns_servers: "9.9.9.9",
    dns_over_tls: DnsOverTlsMode::Strict,
};

impl Settings {
    pub fn profile(self) -> Profile {
        let ip = |text: &str| text.trim().parse().expect("test address");
        let servers = self.dns_servers.split(',').filter(|text| !text.is_empty());
        Profile {
            address: self.address.map(|(address, gateway)| {
                let (address, prefix) = address.split_once('/').expect("a prefix");
                let prefix = prefix.parse().expect("a prefix");
                StaticAddress::new(ip(address), prefix, ip(gateway)).expect("test address")
            }),
            dns_servers: DnsServers::new(servers.map(ip).collect()).expect("test servers"),
            dns_over_tls: self.dns_over_tls,
        }
    }
}

pub struct Session {
    pub netui: Netui,
    pub dns: RunningDns,
    pub iwd: RunningIwd,
    helper: Option<RunningHelper>,
    networks: Vec<WifiNetwork>,
    interfaces: Vec<NetworkInterface>,
    /// Dropped last.
    pub private: PrivateBus,
}

impl Session {
    /// `home`, `cafe` and `eduroam` are in range, and saved. Without a `script`, netui-helper is
    /// not installed.
    pub async fn start(setup: Setup, script: impl Into<Option<Script>>) -> Self {
        let networks = ["home", "cafe", "eduroam"].map(|ssid| network(ssid, "psk", -4000).known());
        Self::with_networks(setup, script, networks.into()).await
    }

    pub async fn with_networks(
        setup: Setup,
        script: impl Into<Option<Script>>,
        networks: Vec<Network>,
    ) -> Self {
        Self::with_bus(PrivateBus::start(), setup, script, networks).await
    }

    pub async fn with_bus(
        private: PrivateBus,
        setup: Setup,
        script: impl Into<Option<Script>>,
        networks: Vec<Network>,
    ) -> Self {
        private.set_reachable(&["192.0.2.1"]);
        let iwd = MockIwd::start(&private, vec![station(3, networks)], Vec::new()).await;
        let dns = MockDns::start(&private, setup, iwd.joined(3)).await;
        let helper = match script.into() {
            Some(script) => Some(MockHelper::start(&private, script, &dns).await),
            None => None,
        };
        let bus = private.bus(TIMEOUTS);
        let mut netui = Netui::new(bus.clone());
        let networks = listed(&bus).await;
        list_networks(&mut netui.app, networks.clone());
        Self {
            netui,
            dns,
            iwd,
            helper,
            networks,
            interfaces: Vec::new(),
            private,
        }
    }

    /// With `eth0` in place of `wlan3`, and no Wi-Fi network.
    pub async fn with_ethernet(setup: Setup, script: impl Into<Option<Script>>) -> Self {
        let setup = Setup {
            ethernet: true,
            ..setup
        };
        let mut session = Self::with_networks(setup, script, Vec::new()).await;
        session.private.write("net/eth0/ifindex", "3\n");
        // Only one link can have that index.
        session.private.write("net/wlan3/ifindex", "9\n");
        session.private.set_reachable_on("eth0", &["192.0.2.1"]);
        session.interfaces = vec![ethernet("eth0")];
        session.list_interfaces();
        session
    }

    fn list_interfaces(&mut self) {
        let interfaces = self.interfaces.clone();
        self.netui
            .apply_backend_event(BackendEvent::InterfacesUpdated(interfaces));
    }

    /// With settings saved for `home`.
    pub async fn with_home(
        setup: Setup,
        script: impl Into<Option<Script>>,
        settings: Settings,
    ) -> Self {
        let mut session = Self::start(setup, script).await;
        session.save("home", settings);
        session
    }

    /// Another netui, which knows only what is on disk. To be called while no action is running.
    pub fn restart(&mut self) {
        self.restart_on(self.netui.actions.bus.clone());
    }

    pub fn restart_with(&mut self, timeouts: Timeouts) {
        self.restart_on(self.private.bus(timeouts));
    }

    fn restart_on(&mut self, bus: Bus) {
        self.restart_unread_on(bus);
        self.read_profiles();
    }

    /// Another netui that has not read the profiles yet.
    pub fn restart_unread(&mut self) {
        self.restart_unread_on(self.netui.actions.bus.clone());
    }

    fn restart_unread_on(&mut self, bus: Bus) {
        self.netui = Netui::new(bus);
        list_networks(&mut self.netui.app, self.networks.clone());
        self.list_interfaces();
    }

    /// What [`Netui::start_backends`] does in the background, here at once.
    pub fn read_profiles(&mut self) {
        let event = stored::read(&self.netui.actions.bus.clone());
        self.netui.apply_backend_event(event);
    }

    pub fn helper(&self) -> &RunningHelper {
        self.helper.as_ref().expect("an installed helper")
    }

    pub fn press(&mut self, code: KeyCode) {
        self.netui
            .handle_terminal_event(Event::Key(KeyEvent::from(code)));
    }

    /// The list as the backend sends it when something has changed.
    pub async fn refresh(&mut self) {
        self.networks = listed(&self.netui.actions.bus.clone()).await;
        list_networks(&mut self.netui.app, self.networks.clone());
    }

    /// Edits the settings of a network, as a user would. For `eth0`, and for a network that the
    /// list shows as connected, this applies them.
    pub fn save(&mut self, ssid: &str, settings: Settings) {
        while self
            .netui
            .app
            .begin_config_edit()
            .expect("a row")
            .display_name()
            != ssid
        {
            self.press(KeyCode::Esc);
            self.press(KeyCode::Down);
        }
        let method = match settings.address {
            Some(_) => Ipv4Method::Static,
            None => Ipv4Method::Dhcp,
        };
        if self.netui.app.edit_config().ipv4_method != method {
            self.press(KeyCode::Right);
        }
        let (address, gateway) = settings.address.unwrap_or_default();
        loop {
            self.press(KeyCode::Down);
            let text = match self.netui.app.edit_field().expect("an open editor") {
                ConfigField::IpAddress => address,
                ConfigField::Gateway => gateway,
                ConfigField::Dns => settings.dns_servers,
                ConfigField::DnsOverTls => break,
                ConfigField::Method => panic!("no DoT field"),
            };
            for _ in 0..40 {
                self.press(KeyCode::Backspace);
            }
            for character in text.chars() {
                self.press(KeyCode::Char(character));
            }
        }
        while self.netui.app.edit_config().dns_over_tls != settings.dns_over_tls {
            self.press(KeyCode::Right);
        }
        self.press(KeyCode::Enter);
        assert!(!self.netui.app.is_editing_config(), "{:?}", self.status());
    }

    pub fn network(&self, ssid: &str) -> WifiNetwork {
        let mut networks = self.networks.iter();
        networks.find(|row| row.ssid == ssid).expect("row").clone()
    }

    pub async fn apply_until(&mut self, done: impl Fn(&BackendEvent) -> bool) {
        loop {
            let event = tokio::time::timeout(PATIENCE, self.netui.recv_backend_event())
                .await
                .expect("no such event")
                .expect("event");
            let is_done = done(&event);
            self.netui.apply_backend_event(event);
            if is_done {
                return;
            }
        }
    }

    pub async fn until_action_ends(&mut self) {
        self.apply_until(|event| matches!(event, BackendEvent::ActionCompleted(_)))
            .await;

        assert_eq!(self.netui.app.input_mode(), &InputMode::Normal);
        // Only the profile outranks the user's files.
        assert!(
            !self
                .dns
                .calls()
                .iter()
                .any(|call| call.contains("networkd"))
        );
        let is_undone = "netui says it is over, but the profile is still on trial";
        if let Some(helper) = &self.helper {
            soon(is_undone, || !helper.has_trial()).await;
        }
        let (status, is_error) = self.status();
        if !is_error && status.contains("DoT strict") {
            assert!(!self.dns.sends_plain_queries(), "{status}");
        }
        for (claim, mode) in [("DoT strict", "yes"), ("DoT off", "no")] {
            if !is_error && status.contains(claim) {
                assert_eq!(self.dns.mode_in_use(), mode, "{status}");
            }
        }
    }

    /// The profiles that were read during an action are read again when it has ended.
    pub async fn until_read_again(&mut self) {
        self.apply_until(|event| matches!(event, BackendEvent::ProfilesRead { .. }))
            .await;
    }

    /// Also waits for a reset of the DNS policy, if it is said to be pending.
    pub async fn until_settled(&mut self) {
        self.until_action_ends().await;
        if self.netui.app.status_message().starts_with("DoT pending") {
            self.apply_until(|event| matches!(event, BackendEvent::DnsOverTlsSet { .. }))
                .await;
        }
    }

    /// Longer than any check of the mocks takes.
    pub async fn assert_no_more_events(&mut self) {
        self.assert_no_event_for(Duration::from_secs(1)).await;
    }

    pub async fn assert_no_event_for(&mut self, time: Duration) {
        let next = self.netui.recv_backend_event();
        assert!(tokio::time::timeout(time, next).await.is_err());
    }

    pub fn start_connection(&mut self, ssid: &str) {
        let network = self.network(ssid);
        let effect = self.netui.app.connect(network, None);
        self.netui.run(effect);
    }

    /// Fails if netui asks about the profile.
    pub async fn connect(&mut self, ssid: &str) {
        self.start_connection(ssid);
        self.until_settled().await;
    }

    /// Fails if netui does not ask about the profile.
    pub async fn connect_until_asked(&mut self, ssid: &str) -> KeepQuestion {
        self.start_connection(ssid);
        self.until_asked().await
    }

    pub async fn until_asked(&mut self) -> KeepQuestion {
        self.apply_until(|event| {
            if let BackendEvent::ActionCompleted(result) = event {
                panic!("netui did not ask: {result:?}");
            }
            matches!(event, BackendEvent::KeepProfile { .. })
        })
        .await;
        match self.netui.app.input_mode() {
            InputMode::Keep { question, .. } => question.clone(),
            mode => panic!("no question: {mode:?}"),
        }
    }

    pub async fn connect_and_keep(&mut self, ssid: &str) -> KeepQuestion {
        let question = self.connect_until_asked(ssid).await;
        self.press(KeyCode::Char('y'));
        self.until_settled().await;
        question
    }

    pub async fn disconnect(&mut self, ssid: &str) {
        let network = self.network(ssid);
        let effect = self.netui.app.begin(Effect::Disconnect { network });
        self.netui.run(effect);
        self.until_settled().await;
    }

    pub fn start_forgetting(&mut self, ssid: &str) {
        let network = self.network(ssid);
        let effect = self.netui.app.begin(Effect::Forget { network });
        self.netui.run(effect);
    }

    pub async fn forget(&mut self, ssid: &str) {
        self.start_forgetting(ssid);
        self.until_action_ends().await;
    }

    pub fn status(&self) -> (&str, bool) {
        (
            self.netui.app.status_message(),
            self.netui.app.status_is_error(),
        )
    }

    pub fn last_log(&self) -> &str {
        self.netui.app.logs().last().expect("a log entry")
    }

    pub fn screen(&mut self, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| render(frame, &mut self.netui.app))
            .expect("draw");
        terminal.backend().to_string()
    }

    pub fn footer(&mut self, width: u16) -> String {
        let screen = self.screen(width, 10);
        screen.lines().nth(8).expect("footer").to_owned()
    }

    /// The profile that networkd has for a network, kept or not.
    pub fn profile_of(&self, ssid: &str) -> Option<Profile> {
        self.dns.profile_of(ssid)
    }

    pub fn is_connected(&self) -> bool {
        self.iwd.station_state(3) == "connected"
    }
}

/// Waits for something that happens on the other side of the bus.
pub async fn soon(expected: &str, is_true: impl Fn() -> bool) {
    let waiting = async {
        while !is_true() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap_or_else(|_| panic!("{expected}"));
}

/// The networks as iwd lists them.
pub async fn listed(bus: &Bus) -> Vec<WifiNetwork> {
    detect_wifi_backend(bus, bus.timeouts.call)
        .await
        .unwrap()
        .expect("a running backend")
        .get_networks()
        .await
        .unwrap()
}
