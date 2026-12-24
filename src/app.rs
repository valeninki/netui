//! UI renderers must use `Color::Reset` or named ANSI 16-color variants only.
//! Do not use `Color::Rgb`, `Color::Indexed`, or hardcoded RGB/hex color values.

use std::collections::HashMap;

use ratatui::widgets::ListState;
use tokio::{
    sync::{mpsc, watch},
    task::AbortHandle,
};
use zbus::zvariant::OwnedObjectPath;

use crate::{
    backend::{
        Ipv4Method, NetworkId, NetworkInterface, WifiConfig, WifiNetwork, WifiSecurity,
        bus::{Bus, Cancel, CancelHandle},
    },
    text::sanitize,
};

pub const BACKEND_EVENT_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
pub enum BackendEvent {
    WifiScanStateChanged(bool),
    WifiTurnedOff,
    WifiNetworksUpdated {
        networks: Vec<WifiNetwork>,
        /// How many actions had ended when the backend began to read the list. If another
        /// has ended since, the list may show what was true before it, and is ignored. The
        /// backend then reads it again.
        actions_seen: u64,
    },
    InterfacesUpdated(Vec<NetworkInterface>),
    /// Every action sends exactly one, and nothing else that changes the status, also when
    /// it is canceled.
    ActionCompleted(Result<String, String>),
    Log(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    /// Asking for the passphrase of the network that was selected, whatever the list shows
    /// by the time it is typed.
    Input {
        network: WifiNetwork,
    },
    /// Asking before `action` is done to `network`, as it was when the question was asked.
    /// Closes by itself if a refresh shows that this is no longer true.
    Confirm {
        action: ConfirmAction,
        network: WifiNetwork,
    },
    Edit {
        target: ConfigTarget,
        field: ConfigField,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    Disconnect,
    Forget,
}

impl ConfirmAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnect => "Disconnect",
            Self::Forget => "Forget",
        }
    }

    /// Whether the action would still do to `now` what was asked about `asked`, which is
    /// the same network in an older list.
    fn still_applies(self, asked: &WifiNetwork, now: &WifiNetwork) -> bool {
        asked.connected == now.connected
            && match self {
                Self::Disconnect => asked.objects.adapter == now.objects.adapter,
                Self::Forget => asked.objects.profile == now.objects.profile,
            }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigField {
    Method,
    IpAddress,
    Gateway,
    Dns,
    DnsOverTls,
}

impl ConfigField {
    pub fn label(self) -> &'static str {
        match self {
            Self::Method => "Method",
            Self::IpAddress => "IP address/CIDR",
            Self::Gateway => "Gateway",
            Self::Dns => "DNS servers",
            Self::DnsOverTls => "DoT mode",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConfigTarget {
    Ethernet {
        interface: String,
    },
    Wifi {
        ssid: String,
        security: WifiSecurity,
    },
}

impl ConfigTarget {
    /// The raw name. Sanitize it before drawing it.
    pub fn display_name(&self) -> &str {
        match self {
            Self::Ethernet { interface } => interface,
            Self::Wifi { ssid, .. } => ssid,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectedNetworkAction {
    Connect {
        network: WifiNetwork,
        password: String,
    },
    Disconnect {
        network: WifiNetwork,
    },
    Forget {
        network: WifiNetwork,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    Wifi,
    Interfaces,
}

/// What a row of the left pane stands for, whatever its position is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionId {
    Ethernet(String),
    Wifi(NetworkId),
}

/// The row of the left pane that is selected.
enum Connection<'a> {
    Ethernet(&'a NetworkInterface),
    Wifi(&'a WifiNetwork),
}

pub struct App {
    wifi_networks: Vec<WifiNetwork>,
    interfaces: Vec<NetworkInterface>,
    bus: Bus,
    backend_event_tx: mpsc::Sender<BackendEvent>,
    backend_event_rx: mpsc::Receiver<BackendEvent>,
    /// Kept while its row is missing, so that the selection never passes to another row
    /// by itself, and is back when the row is.
    selected_connection: Option<ConnectionId>,
    /// The name of an interface. Kept like `selected_connection`.
    selected_interface: Option<String>,
    /// These hold the scroll position. Their row is worked out when they are read.
    wifi_list_state: ListState,
    interface_list_state: ListState,
    active_pane: ActivePane,
    wifi_scanning: bool,
    show_ipv6: bool,
    is_busy: bool,
    running_action: Option<CancelHandle>,
    actions_ended: watch::Sender<u64>,
    /// The last connection or disconnection on each adapter. After its action has ended,
    /// it may still be setting the DNS policy.
    adapter_tasks: HashMap<OwnedObjectPath, AbortHandle>,
    input_mode: InputMode,
    input_buffer: String,
    edit_config: WifiConfig,
    session_profiles: HashMap<ConfigTarget, WifiConfig>,
    should_quit: bool,
    status_message: String,
    last_error: Option<String>,
    logs: Vec<String>,
}

impl App {
    pub fn new(bus: Bus) -> Self {
        let (backend_event_tx, backend_event_rx) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);

        Self {
            wifi_networks: Vec::new(),
            interfaces: Vec::new(),
            bus,
            backend_event_tx,
            backend_event_rx,
            selected_connection: None,
            selected_interface: None,
            wifi_list_state: ListState::default(),
            interface_list_state: ListState::default(),
            active_pane: ActivePane::Wifi,
            wifi_scanning: false,
            show_ipv6: false,
            is_busy: false,
            running_action: None,
            actions_ended: watch::Sender::new(0),
            adapter_tasks: HashMap::new(),
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            edit_config: WifiConfig::default(),
            session_profiles: HashMap::new(),
            should_quit: false,
            status_message: "Waiting for backend updates".into(),
            last_error: None,
            logs: Vec::new(),
        }
    }

    pub fn bus(&self) -> Bus {
        self.bus.clone()
    }

    pub fn actions_ended(&self) -> watch::Receiver<u64> {
        self.actions_ended.subscribe()
    }

    pub fn backend_event_sender(&self) -> mpsc::Sender<BackendEvent> {
        self.backend_event_tx.clone()
    }

    pub async fn recv_backend_event(&mut self) -> Option<BackendEvent> {
        self.backend_event_rx.recv().await
    }

    pub fn apply_backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::WifiScanStateChanged(scanning) => {
                self.wifi_scanning = scanning;
                self.update_busy_state();
            }
            BackendEvent::WifiTurnedOff => {
                self.wifi_scanning = false;
                self.wifi_networks.clear();
                self.cancel_outdated_confirmation();
                self.update_busy_state();
                self.last_error = None;
                self.status_message = "Wi-Fi turned off".into();
            }
            BackendEvent::WifiNetworksUpdated {
                networks,
                actions_seen,
            } => {
                if actions_seen != *self.actions_ended.borrow() {
                    return;
                }
                self.wifi_networks = networks;
                self.sort_wifi_networks();
                self.select_first_rows();
                self.cancel_outdated_confirmation();
            }
            BackendEvent::InterfacesUpdated(interfaces) => {
                self.interfaces = interfaces;
                self.select_first_rows();
            }
            BackendEvent::ActionCompleted(result) => {
                self.running_action = None;
                self.actions_ended.send_modify(|ended| *ended += 1);
                self.update_busy_state();

                match result {
                    Ok(status) => {
                        self.status_message = status.clone();
                        self.last_error = None;
                        self.add_log(status);
                    }
                    Err(error) => {
                        let message = format!("Error: {error}");
                        self.last_error = Some(message.clone());
                        self.add_log(message);
                    }
                }
            }
            BackendEvent::Log(message) => self.add_log(message),
            BackendEvent::Error(error) => {
                let message = format!("Error: {error}");
                self.last_error = Some(message.clone());
                self.add_log(message);
            }
        }
    }

    pub fn wifi_networks(&self) -> &[WifiNetwork] {
        &self.wifi_networks
    }

    pub fn show_ipv6(&self) -> bool {
        self.show_ipv6
    }

    pub fn toggle_show_ipv6(&mut self) {
        self.show_ipv6 = !self.show_ipv6;
        self.last_error = None;
        self.status_message = format!(
            "IPv6 display: {}",
            if self.show_ipv6 {
                "enabled"
            } else {
                "disabled"
            }
        );
    }

    pub fn interfaces(&self) -> &[NetworkInterface] {
        &self.interfaces
    }

    pub fn wifi_list_state(&mut self) -> &mut ListState {
        let row = self
            .connection_ids()
            .iter()
            .position(|id| Some(id) == self.selected_connection.as_ref());
        self.wifi_list_state.select(row);
        &mut self.wifi_list_state
    }

    pub fn interface_list_state(&mut self) -> &mut ListState {
        let row = self
            .interfaces
            .iter()
            .position(|interface| Some(&interface.name) == self.selected_interface.as_ref());
        self.interface_list_state.select(row);
        &mut self.interface_list_state
    }

    pub fn active_pane(&self) -> ActivePane {
        self.active_pane
    }

    pub fn is_active_pane(&self, pane: ActivePane) -> bool {
        self.active_pane == pane
    }

    pub fn toggle_active_pane(&mut self) {
        self.active_pane = match self.active_pane {
            ActivePane::Wifi => ActivePane::Interfaces,
            ActivePane::Interfaces => ActivePane::Wifi,
        };
    }

    pub fn next_selection(&mut self) {
        self.move_selection(true);
    }

    pub fn previous_selection(&mut self) {
        self.move_selection(false);
    }

    fn move_selection(&mut self, forwards: bool) {
        match self.active_pane {
            ActivePane::Wifi => {
                let rows = self.connection_ids();
                step(&mut self.selected_connection, rows, forwards);
            }
            ActivePane::Interfaces => {
                let rows = self.interface_names();
                step(&mut self.selected_interface, rows, forwards);
            }
        }
    }

    pub fn toggle_selected_network(&mut self) -> Option<SelectedNetworkAction> {
        self.last_error = None;
        let network = match self.selected_connection() {
            Some(Connection::Wifi(network)) => network.clone(),
            Some(Connection::Ethernet(_)) => {
                self.status_message = "Use e to configure the selected Ethernet interface".into();
                return None;
            }
            None => {
                self.status_message = "No network connection selected".into();
                return None;
            }
        };

        if network.connected {
            self.status_message = format!("Disconnect from {}?", network.ssid);
            self.input_mode = InputMode::Confirm {
                action: ConfirmAction::Disconnect,
                network,
            };
            return None;
        }

        if network.is_known() || !network.secure || matches!(network.security, WifiSecurity::Open) {
            self.status_message = format!("Connecting to {}...", network.ssid);
            return Some(SelectedNetworkAction::Connect {
                network,
                password: String::new(),
            });
        }

        self.input_buffer.clear();
        self.status_message = format!("Enter password for {}", network.ssid);
        self.input_mode = InputMode::Input { network };
        None
    }

    pub fn show_wired_link_control_unavailable(&mut self) {
        if self.selected_wired_interface().is_none() {
            self.status_message = "No wired interface selected".into();
        } else {
            self.status_message = "Wired link control is not available".into();
        }
    }

    pub fn input_mode(&self) -> &InputMode {
        &self.input_mode
    }

    pub fn input_buffer(&self) -> &str {
        &self.input_buffer
    }

    pub fn push_input_character(&mut self, character: char) {
        match &self.input_mode {
            InputMode::Input { .. } => self.input_buffer.push(character),
            InputMode::Edit { field, .. } => {
                if let Some(value) = self.edit_value_mut(*field) {
                    value.push(character);
                }
            }
            InputMode::Normal | InputMode::Confirm { .. } => {}
        }
    }

    pub fn delete_input_character(&mut self) {
        match &self.input_mode {
            InputMode::Input { .. } => {
                self.input_buffer.pop();
            }
            InputMode::Edit { field, .. } => {
                if let Some(value) = self.edit_value_mut(*field) {
                    value.pop();
                }
            }
            InputMode::Normal | InputMode::Confirm { .. } => {}
        }
    }

    pub fn submit_password(&mut self) -> Option<(WifiNetwork, String)> {
        let InputMode::Input { network } = &self.input_mode else {
            return None;
        };
        let network = network.clone();
        let password = std::mem::take(&mut self.input_buffer);

        self.last_error = None;
        self.status_message = format!("Connecting to {}...", network.ssid);
        self.input_mode = InputMode::Normal;

        Some((network, password))
    }

    pub fn cancel_password_input(&mut self) {
        if matches!(&self.input_mode, InputMode::Input { .. }) {
            self.input_buffer.clear();
            self.input_mode = InputMode::Normal;
            self.status_message = "Connection canceled".into();
        }
    }

    /// Asks whether to forget the selected network, if there is something to forget.
    pub fn forget_selected_network(&mut self) {
        self.last_error = None;
        if self.active_pane != ActivePane::Wifi {
            self.status_message = "d works only in the Network Connections pane".into();
            return;
        }

        self.status_message = match self.selected_connection() {
            Some(Connection::Wifi(network)) if network.is_known() => {
                let network = network.clone();
                let question = format!("Forget {}?", network.ssid);
                self.input_mode = InputMode::Confirm {
                    action: ConfirmAction::Forget,
                    network,
                };
                question
            }
            Some(Connection::Wifi(network)) => format!("{} has no saved profile", network.ssid),
            Some(Connection::Ethernet(_)) => {
                "Ethernet interfaces do not have Wi-Fi profiles to forget".into()
            }
            None => "No Wi-Fi network selected".into(),
        };
    }

    pub fn submit_confirmation(&mut self) -> Option<SelectedNetworkAction> {
        let InputMode::Confirm { action, network } = &self.input_mode else {
            return None;
        };
        let (action, network) = (*action, network.clone());

        self.last_error = None;
        self.input_mode = InputMode::Normal;
        Some(match action {
            ConfirmAction::Disconnect => {
                self.status_message = format!("Disconnecting from {}...", network.ssid);
                SelectedNetworkAction::Disconnect { network }
            }
            ConfirmAction::Forget => {
                self.status_message = format!("Forgetting network {}...", network.ssid);
                SelectedNetworkAction::Forget { network }
            }
        })
    }

    pub fn cancel_confirmation(&mut self) {
        if let InputMode::Confirm { action, .. } = &self.input_mode {
            self.status_message = format!("{} canceled", action.label());
            self.input_mode = InputMode::Normal;
        }
    }

    /// Closes the confirmation if the list no longer shows the network it asks about, or
    /// shows it in another state. The answer was meant for what the question said.
    fn cancel_outdated_confirmation(&mut self) {
        let InputMode::Confirm { action, network } = &self.input_mode else {
            return;
        };
        let id = network.id();
        let reason = match self.wifi_networks.iter().find(|now| now.id() == id) {
            Some(now) if action.still_applies(network, now) => return,
            Some(_) => "has changed",
            None => "is no longer available",
        };

        self.last_error = None;
        self.status_message = format!("{} canceled: {} {reason}", action.label(), network.ssid);
        self.input_mode = InputMode::Normal;
    }

    pub fn begin_config_edit(&mut self) -> Option<ConfigTarget> {
        if self.is_busy {
            self.show_wait_message();
            return None;
        }

        let Some(target) = self.selected_config_target() else {
            self.status_message = "Select an Ethernet or Wi-Fi connection first".into();
            return None;
        };

        self.last_error = None;
        self.edit_config = self.session_profile(&target);
        self.input_mode = InputMode::Edit {
            target: target.clone(),
            field: ConfigField::Method,
        };
        self.status_message = format!("Configure profile for {}", target.display_name());
        Some(target)
    }

    pub fn wifi_config(&self, network: &WifiNetwork) -> WifiConfig {
        self.session_profile(&ConfigTarget::wifi(network))
    }

    pub fn is_editing_config(&self) -> bool {
        matches!(&self.input_mode, InputMode::Edit { .. })
    }

    pub fn edit_field(&self) -> Option<ConfigField> {
        match &self.input_mode {
            InputMode::Edit { field, .. } => Some(*field),
            _ => None,
        }
    }

    pub fn edit_target(&self) -> Option<&ConfigTarget> {
        match &self.input_mode {
            InputMode::Edit { target, .. } => Some(target),
            _ => None,
        }
    }

    pub fn edit_config(&self) -> &WifiConfig {
        &self.edit_config
    }

    pub fn toggle_edit_method(&mut self) {
        self.edit_config.ipv4_method = match self.edit_config.ipv4_method {
            Ipv4Method::Dhcp => Ipv4Method::Static,
            Ipv4Method::Static => Ipv4Method::Dhcp,
        };
    }

    pub fn cycle_edit_dot_mode(&mut self, backwards: bool) {
        use crate::backend::DnsOverTlsMode;

        self.edit_config.dns_over_tls = match (self.edit_config.dns_over_tls, backwards) {
            (DnsOverTlsMode::Default, false) | (DnsOverTlsMode::Strict, true) => {
                DnsOverTlsMode::Off
            }
            (DnsOverTlsMode::Off, false) | (DnsOverTlsMode::Default, true) => {
                DnsOverTlsMode::Strict
            }
            (DnsOverTlsMode::Strict, false) | (DnsOverTlsMode::Off, true) => {
                DnsOverTlsMode::Default
            }
        };
    }

    pub fn next_config_field(&mut self) {
        if let InputMode::Edit { field, .. } = &mut self.input_mode {
            *field = next_config_field(*field, self.edit_config.ipv4_method);
        }
    }

    pub fn previous_config_field(&mut self) {
        if let InputMode::Edit { field, .. } = &mut self.input_mode {
            *field = previous_config_field(*field, self.edit_config.ipv4_method);
        }
    }

    pub fn submit_config(&mut self) -> bool {
        let InputMode::Edit { target, .. } = &self.input_mode else {
            return false;
        };

        let target = target.clone();
        let mut config = self.edit_config.clone();
        config.ip_address = config.ip_address.trim().to_owned();
        config.gateway = config.gateway.trim().to_owned();
        config.dns_servers = config.dns_servers.trim().to_owned();

        if let Err(error) = config.validate() {
            self.last_error = Some(format!("Error: {error}"));
            return false;
        }

        self.session_profiles.insert(target, config);
        self.last_error = None;
        self.status_message = "Session profile updated".into();
        self.input_mode = InputMode::Normal;
        self.add_log("Session profile updated".into());
        true
    }

    pub fn cancel_config_edit(&mut self) {
        if matches!(&self.input_mode, InputMode::Edit { .. }) {
            self.input_mode = InputMode::Normal;
            self.edit_config = WifiConfig::default();
            self.status_message = "Profile editing canceled".into();
        }
    }

    /// May hold raw SSIDs and D-Bus errors. Sanitize it before drawing it.
    pub fn status_message(&self) -> &str {
        self.last_error.as_deref().unwrap_or(&self.status_message)
    }

    pub fn status_is_error(&self) -> bool {
        self.last_error.is_some()
    }

    /// Logs exist only to be read, so they are stored sanitized.
    pub fn add_log(&mut self, message: String) {
        self.logs.push(sanitize(&message));
        if self.logs.len() > 5 {
            self.logs.remove(0);
        }
    }

    pub fn wifi_scanning(&self) -> bool {
        self.wifi_scanning
    }

    pub fn is_busy(&self) -> bool {
        self.is_busy
    }

    /// `None` if something else is still running. Otherwise the caller has to send exactly
    /// one [`BackendEvent::ActionCompleted`].
    pub fn begin_backend_action(&mut self) -> Option<Cancel> {
        if self.is_busy {
            self.show_wait_message();
            return None;
        }

        let (handle, cancel) = Cancel::new();
        self.running_action = Some(handle);
        self.update_busy_state();
        Some(cancel)
    }

    pub fn action_is_running(&self) -> bool {
        self.running_action.is_some()
    }

    /// Asks the running action to stop. It goes on until it reports back, because a new one
    /// could otherwise be hit by what is left of it.
    pub fn cancel_action(&mut self) {
        if let Some(action) = &self.running_action
            && !action.is_canceled()
        {
            action.cancel();
            self.last_error = None;
            self.status_message = "Canceling...".into();
        }
    }

    /// Ends what is left of the previous connection or disconnection on `adapter`, so that
    /// its DNS policy cannot replace the one that `task` sets.
    pub fn replace_adapter_task(&mut self, adapter: OwnedObjectPath, task: AbortHandle) {
        if let Some(previous) = self.adapter_tasks.insert(adapter, task) {
            previous.abort();
        }
    }

    pub fn show_wait_message(&mut self) {
        self.status_message = "Please wait...".into();
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    /// Gives each pane a selection as soon as it has rows. Later updates leave it alone.
    fn select_first_rows(&mut self) {
        if self.selected_connection.is_none() {
            self.selected_connection = self.connection_ids().into_iter().next();
        }
        if self.selected_interface.is_none() {
            self.selected_interface = self.interface_names().into_iter().next();
        }
    }

    fn update_busy_state(&mut self) {
        self.is_busy = self.wifi_scanning || self.running_action.is_some();
    }

    fn sort_wifi_networks(&mut self) {
        self.wifi_networks.sort_by(|left, right| {
            right
                .connected
                .cmp(&left.connected)
                .then_with(|| right.signal_strength.cmp(&left.signal_strength))
                .then_with(|| left.ssid.cmp(&right.ssid))
        });
    }

    /// The rows of the left pane, in the order they are drawn.
    fn connection_ids(&self) -> Vec<ConnectionId> {
        let wired = self
            .interfaces
            .iter()
            .filter(|interface| interface.is_wired)
            .map(|interface| ConnectionId::Ethernet(interface.name.clone()));
        let wifi = self
            .wifi_networks
            .iter()
            .map(|network| ConnectionId::Wifi(network.id()));
        wired.chain(wifi).collect()
    }

    /// The rows of the right pane, in the order they are drawn.
    fn interface_names(&self) -> Vec<String> {
        self.interfaces
            .iter()
            .map(|interface| interface.name.clone())
            .collect()
    }

    /// `None` if the selected row is missing from the current list.
    fn selected_connection(&self) -> Option<Connection<'_>> {
        match self.selected_connection.as_ref()? {
            ConnectionId::Ethernet(name) => self.wired_interface(name).map(Connection::Ethernet),
            ConnectionId::Wifi(id) => self
                .wifi_networks
                .iter()
                .find(|network| network.id() == *id)
                .map(Connection::Wifi),
        }
    }

    fn wired_interface(&self, name: &str) -> Option<&NetworkInterface> {
        self.interfaces
            .iter()
            .find(|interface| interface.is_wired && interface.name == name)
    }

    fn selected_wired_interface(&self) -> Option<&NetworkInterface> {
        match self.active_pane {
            ActivePane::Wifi => match self.selected_connection()? {
                Connection::Ethernet(interface) => Some(interface),
                Connection::Wifi(_) => None,
            },
            ActivePane::Interfaces => self.wired_interface(self.selected_interface.as_ref()?),
        }
    }

    fn selected_config_target(&self) -> Option<ConfigTarget> {
        if self.active_pane == ActivePane::Wifi
            && let Some(Connection::Wifi(network)) = self.selected_connection()
        {
            return Some(ConfigTarget::wifi(network));
        }

        self.selected_wired_interface()
            .map(|interface| ConfigTarget::Ethernet {
                interface: interface.name.clone(),
            })
    }

    fn session_profile(&self, target: &ConfigTarget) -> WifiConfig {
        self.session_profiles
            .get(target)
            .cloned()
            .unwrap_or_else(|| match target {
                ConfigTarget::Wifi { ssid, .. } => self.default_wifi_config(ssid),
                ConfigTarget::Ethernet { .. } => WifiConfig::default(),
            })
    }

    fn default_wifi_config(&self, ssid: &str) -> WifiConfig {
        if ssid.eq_ignore_ascii_case("eduroam") {
            WifiConfig {
                dns_over_tls: crate::backend::DnsOverTlsMode::Off,
                ..WifiConfig::default()
            }
        } else {
            WifiConfig::default()
        }
    }

    fn edit_value_mut(&mut self, field: ConfigField) -> Option<&mut String> {
        match field {
            ConfigField::IpAddress => Some(&mut self.edit_config.ip_address),
            ConfigField::Gateway => Some(&mut self.edit_config.gateway),
            ConfigField::Dns => Some(&mut self.edit_config.dns_servers),
            ConfigField::Method | ConfigField::DnsOverTls => None,
        }
    }
}

impl ConfigTarget {
    fn wifi(network: &WifiNetwork) -> Self {
        Self::Wifi {
            ssid: network.ssid.clone(),
            security: network.security,
        }
    }
}

/// Moves the selection by one row, wrapping around. With no selected row in the list it
/// starts at the end it comes from.
fn step<T: PartialEq>(selected: &mut Option<T>, mut rows: Vec<T>, forwards: bool) {
    let Some(last) = rows.len().checked_sub(1) else {
        return;
    };
    let current = rows.iter().position(|row| Some(row) == selected.as_ref());
    let next = match (current, forwards) {
        (Some(row), true) if row < last => row + 1,
        (_, true) => 0,
        (Some(row), false) if row > 0 => row - 1,
        (_, false) => last,
    };
    *selected = Some(rows.swap_remove(next));
}

fn next_config_field(field: ConfigField, method: Ipv4Method) -> ConfigField {
    match (field, method) {
        (ConfigField::Method, Ipv4Method::Static) => ConfigField::IpAddress,
        (ConfigField::Method, Ipv4Method::Dhcp) | (ConfigField::Gateway, _) => ConfigField::Dns,
        (ConfigField::IpAddress, _) => ConfigField::Gateway,
        (ConfigField::Dns, _) => ConfigField::DnsOverTls,
        (ConfigField::DnsOverTls, _) => ConfigField::Method,
    }
}

fn previous_config_field(field: ConfigField, method: Ipv4Method) -> ConfigField {
    match (field, method) {
        (ConfigField::Method, _) => ConfigField::DnsOverTls,
        (ConfigField::IpAddress, _) => ConfigField::Method,
        (ConfigField::Gateway, _) => ConfigField::IpAddress,
        (ConfigField::Dns, Ipv4Method::Static) => ConfigField::Gateway,
        (ConfigField::Dns, Ipv4Method::Dhcp) => ConfigField::Method,
        (ConfigField::DnsOverTls, _) => ConfigField::Dns,
    }
}

#[cfg(test)]
mod tests {
    use super::{App, BackendEvent, ConfigField, ConfigTarget};
    use crate::{
        backend::{DnsOverTlsMode, Ipv4Method, WifiConfig, WifiSecurity, bus::Bus},
        behavior_tests::{known, list_networks, open},
    };

    #[test]
    fn accepts_dhcp_and_static_profile_configurations() {
        assert!(WifiConfig::default().validate().is_ok());
        assert!(
            WifiConfig {
                ipv4_method: Ipv4Method::Static,
                ip_address: "192.0.2.10/24".into(),
                gateway: "192.0.2.1".into(),
                dns_servers: "1.1.1.1, 9.9.9.9".into(),
                ..WifiConfig::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn rejects_invalid_profile_values() {
        assert!(
            WifiConfig {
                ipv4_method: Ipv4Method::Static,
                ip_address: "192.0.2.10".into(),
                gateway: "192.0.2.1".into(),
                ..WifiConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            WifiConfig {
                dns_servers: "invalid".into(),
                ..WifiConfig::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn unknown_wifi_profiles_open_with_dhcp_defaults() {
        let mut app = App::new(Bus::default());
        list_networks(&mut app, vec![open("guest", 80)]);

        assert_eq!(
            app.begin_config_edit(),
            Some(ConfigTarget::Wifi {
                ssid: "guest".into(),
                security: WifiSecurity::Open,
            })
        );
        assert_eq!(app.edit_config().ipv4_method, Ipv4Method::Dhcp);
        app.next_config_field();
        assert_eq!(app.edit_field(), Some(ConfigField::Dns));
    }

    #[test]
    fn profile_edits_are_stored_in_the_session() {
        let mut app = App::new(Bus::default());
        list_networks(&mut app, vec![known("saved", 80)]);

        app.begin_config_edit();
        app.toggle_edit_method();
        app.next_config_field();
        for character in "192.0.2.10/24".chars() {
            app.push_input_character(character);
        }
        app.next_config_field();
        for character in "192.0.2.1".chars() {
            app.push_input_character(character);
        }
        assert!(app.submit_config());
        assert_eq!(app.status_message(), "Session profile updated");
        assert_eq!(
            app.wifi_config(&known("saved", 80)).ipv4_method,
            Ipv4Method::Static
        );
    }

    #[test]
    fn eduroam_defaults_to_dhcp_with_dot_disabled() {
        let app = App::new(Bus::default());
        let config = app.wifi_config(&known("EDUROAM", 80));

        assert_eq!(config.ipv4_method, Ipv4Method::Dhcp);
        assert_eq!(config.dns_over_tls, DnsOverTlsMode::Off);
    }

    #[test]
    fn wifi_turning_off_preserves_wired_connections_without_an_error() {
        let mut app = App::new(Bus::default());
        list_networks(&mut app, vec![open("guest", 80)]);

        app.apply_backend_event(BackendEvent::WifiTurnedOff);

        assert!(app.wifi_networks().is_empty());
        assert!(!app.status_is_error());
        assert_eq!(app.status_message(), "Wi-Fi turned off");
    }

    #[test]
    fn every_log_entry_is_sanitized() {
        const HOSTILE: &str = "a\u{1b}]0;owned\u{7}\n\u{9b}2J\u{202e}b";
        const SHOWN: &str = "a�]0;owned���2J�b";
        let mut app = App::new(Bus::default());

        app.apply_backend_event(BackendEvent::ActionCompleted(Ok(HOSTILE.into())));
        app.apply_backend_event(BackendEvent::ActionCompleted(Err(HOSTILE.into())));
        app.apply_backend_event(BackendEvent::Error(HOSTILE.into()));
        app.apply_backend_event(BackendEvent::Log(HOSTILE.into()));

        let error = format!("Error: {SHOWN}");
        assert_eq!(app.logs, [SHOWN, &error, &error, SHOWN]);
    }

    #[test]
    fn toggling_ipv6_updates_the_status_message() {
        let mut app = App::new(Bus::default());

        assert!(!app.show_ipv6());
        app.toggle_show_ipv6();
        assert!(app.show_ipv6());
        assert_eq!(app.status_message(), "IPv6 display: enabled");

        app.toggle_show_ipv6();
        assert!(!app.show_ipv6());
        assert_eq!(app.status_message(), "IPv6 display: disabled");
    }
}
