mod profiles;
mod status;

use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use netui_helper::{DnsOverTlsMode, InterfaceName};
use ratatui::widgets::ListState;
use tokio::sync::{mpsc, watch};

use crate::{
    event::{BackendEvent, Effect, Ending, KeepQuestion, Source},
    model::{ConfigTarget, Ipv4Method, NetworkId, NetworkInterface, WifiConfig, WifiNetwork},
    secret::Secret,
};

use self::{
    profiles::{Profiles, SavedProfile},
    status::StatusLine,
};

/// How long a message keeps the footer from showing a scan. Long enough to read it.
pub const NEWS_DURATION: Duration = Duration::from_secs(5);

/// Takes the answer to a question of the running action. Dropping it refuses the question.
#[derive(Debug)]
pub struct Answer<T>(mpsc::Sender<T>);

/// Two are the same if they answer the same question.
impl<T> PartialEq for Answer<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl<T> Eq for Answer<T> {}

/// A dialog holds what it needs, so that closing it wipes what was typed and refuses its question.
#[derive(Debug, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    /// Asking for the passphrase of the network that was selected, whatever the list shows
    /// by the time it is typed. Either before connecting to it, or because the action that is
    /// connecting has asked, see [`BackendEvent::AskPassword`].
    Input {
        network: WifiNetwork,
        typed: Secret,
        /// Takes the passphrase if the running action has asked for it.
        answer: Option<Answer<Secret>>,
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
        config: WifiConfig,
    },
    /// Asking whether to keep a profile that is already in use. The action that asks closes
    /// this if nobody answers.
    Keep {
        question: KeepQuestion,
        answer: Answer<bool>,
    },
    /// The log view. `scroll` counts the screen rows below the last one shown, so that 0
    /// follows the newest entry.
    Log {
        scroll: usize,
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

#[derive(Default)]
struct RunningAction {
    /// The user no longer wants it. It goes on until it reports back.
    is_canceled: bool,
}

/// What netui shows, and what follows from a key or an event. It does nothing itself: what has to be
/// done is returned as an [`Effect`].
pub struct App {
    wifi_networks: Vec<WifiNetwork>,
    interfaces: Vec<NetworkInterface>,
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
    running_action: Option<RunningAction>,
    actions_ended: watch::Sender<u64>,
    input_mode: InputMode,
    /// What was saved and kept.
    profiles: Profiles,
    /// The profiles were read while an action was running, so they are read again when it has
    /// ended. They show a change on trial then, and only the outcome of the action counts.
    must_read_again: bool,
    /// Quit as soon as the running action has ended.
    is_quitting: bool,
    should_quit: bool,
    /// What the user has to know after netui has ended.
    last_words: Option<String>,
    status: StatusLine,
    /// Whether a backend has told anything yet.
    reported: bool,
    wifi_off: bool,
}

impl App {
    pub fn new() -> Self {
        Self {
            wifi_networks: Vec::new(),
            interfaces: Vec::new(),
            selected_connection: None,
            selected_interface: None,
            wifi_list_state: ListState::default(),
            interface_list_state: ListState::default(),
            active_pane: ActivePane::Wifi,
            wifi_scanning: false,
            show_ipv6: false,
            running_action: None,
            actions_ended: watch::Sender::new(0),
            input_mode: InputMode::Normal,
            profiles: Profiles::default(),
            must_read_again: false,
            is_quitting: false,
            should_quit: false,
            last_words: None,
            status: StatusLine::default(),
            reported: false,
            wifi_off: false,
        }
    }

    pub fn actions_ended(&self) -> watch::Receiver<u64> {
        self.actions_ended.subscribe()
    }

    #[must_use]
    pub fn apply_backend_event(&mut self, event: BackendEvent) -> Option<Effect> {
        match event {
            BackendEvent::WifiScanStateChanged(scanning) => self.wifi_scanning = scanning,
            BackendEvent::WifiTurnedOff => {
                self.clear_wifi_networks();
                self.recover(Source::Wifi);
                self.recover(Source::WifiScan);
                self.reported = true;
                // It is sent again and again. Only the change is news, and even that does
                // not hide why something failed.
                if !self.wifi_off {
                    self.wifi_off = true;
                    self.status.drop_notice_unless_error();
                    self.add_log("[Wi-Fi] turned off".into());
                }
            }
            BackendEvent::WifiServiceLeft { stopped } => {
                self.clear_wifi_networks();
                self.wifi_off = false;
                // It does not work again. It only no longer matters.
                self.status.drop_failure(Source::WifiScan);
                if let Some(service) = stopped {
                    self.status.drop_notice_unless_error();
                    self.fail(Source::Wifi, format!("{service} is not running"));
                }
            }
            BackendEvent::WifiNetworksUpdated {
                networks,
                actions_seen,
            } => {
                self.recover(Source::Wifi);
                self.reported = true;
                if std::mem::take(&mut self.wifi_off) {
                    self.add_log("[Wi-Fi] turned on".into());
                }
                if actions_seen != *self.actions_ended.borrow() {
                    return None;
                }
                self.wifi_networks = networks;
                self.sort_wifi_networks();
                self.select_first_rows();
                self.cancel_outdated_confirmation();
            }
            BackendEvent::InterfacesUpdated(interfaces) => {
                self.recover(Source::Networkd);
                self.reported = true;
                self.interfaces = interfaces;
                self.select_first_rows();
            }
            BackendEvent::ActionProgress(text) => {
                self.close_questions();
                self.notify(text);
            }
            BackendEvent::AskPassword { network, answer } => {
                // The user may have canceled while iwd was about to ask.
                if self
                    .running_action
                    .as_ref()
                    .is_none_or(|action| action.is_canceled)
                {
                    return None;
                }
                self.notify(format!("iwd asks for the password of {}", network.ssid));
                // At most the log can be open, as for `KeepProfile`.
                self.input_mode = InputMode::Input {
                    network,
                    typed: Secret::for_typing(),
                    answer: Some(Answer(answer)),
                };
            }
            BackendEvent::KeepProfile { question, answer } => {
                self.notify(format!(
                    "Keep {} on {}?",
                    question.settings, question.interface
                ));
                // At most the log can be open. Everything else waits for the action to end.
                self.input_mode = InputMode::Keep {
                    question,
                    answer: Answer(answer),
                };
            }
            BackendEvent::ProfileKept { target, profile } => self.profiles.keep(target, profile),
            BackendEvent::ProfileRemoved { target } => self.profiles.remove(&target),
            BackendEvent::ProfilesRead { .. } if self.running_action.is_some() => {
                self.must_read_again = self.profiles.is_unread();
            }
            BackendEvent::ProfilesRead { found, notes } => {
                for note in self.profiles.read(found, notes) {
                    self.add_log(note);
                }
            }
            BackendEvent::NetworkForgotten {
                ssid,
                interface,
                uncertain,
            } => self.profiles.forget(ssid, interface, uncertain),
            BackendEvent::ProfileUnconfirmed { target } => self.profiles.unconfirm(target),
            BackendEvent::ActionCompleted(result) => {
                self.close_questions();
                self.running_action = None;
                self.profiles.drop_unkept();
                let action = self.action_number();
                self.actions_ended.send_modify(|ended| *ended += 1);

                match result {
                    Ok(status) => {
                        self.status.notify_ended(action, status.clone());
                        self.add_log(status);
                    }
                    Err(error) => {
                        let message = format!("Error: {error}");
                        self.notify_error(message.clone());
                        self.add_log(message);
                        if self.is_quitting {
                            self.last_words = Some(error);
                        }
                    }
                }
                self.should_quit |= self.is_quitting;
                if std::mem::take(&mut self.must_read_again) {
                    return Some(Effect::ReadProfiles);
                }
            }
            BackendEvent::DnsOverTlsSet { action, result } => match result {
                Ok(status) => {
                    self.add_log(format!("[DNS] {status}"));
                    if self.status.is_ended_by(action) {
                        self.notify(status);
                    }
                }
                Err(error) => {
                    self.add_log(format!("[DNS] Error: {error}"));
                    self.notify_error(error);
                }
            },
            BackendEvent::Log(message) => self.add_log(message),
            BackendEvent::Failed { source, error } => self.fail(source, error),
            BackendEvent::Recovered(source) => self.recover(source),
        }
        None
    }

    fn notify(&mut self, message: impl Into<String>) {
        self.status.notify(message);
    }

    fn notify_error(&mut self, message: String) {
        self.status.notify_error(message);
    }

    fn fail(&mut self, source: Source, error: String) {
        self.reported = true;
        self.status.fail(source, error);
    }

    fn recover(&mut self, source: Source) {
        self.status.recover(source);
    }

    pub fn wifi_networks(&self) -> &[WifiNetwork] {
        &self.wifi_networks
    }

    pub fn show_ipv6(&self) -> bool {
        self.show_ipv6
    }

    pub fn toggle_show_ipv6(&mut self) {
        self.show_ipv6 = !self.show_ipv6;
        self.notify(format!(
            "IPv6 display: {}",
            if self.show_ipv6 {
                "enabled"
            } else {
                "disabled"
            }
        ));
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

    /// Enter in the left pane: asks first if something has to be asked.
    #[must_use]
    pub fn toggle_selected_network(&mut self) -> Option<Effect> {
        let network = match self.selected_connection() {
            Some(Connection::Wifi(network)) => network.clone(),
            Some(Connection::Ethernet(_)) => {
                self.notify("Use e to configure the selected Ethernet interface");
                return None;
            }
            None => {
                self.notify("No network connection selected");
                return None;
            }
        };

        if network.connected {
            self.notify(format!("Disconnect from {}?", network.ssid));
            self.input_mode = InputMode::Confirm {
                action: ConfirmAction::Disconnect,
                network,
            };
            return None;
        }

        if let Some(reason) = network.cannot_join() {
            self.add_log(reason.clone());
            self.notify_error(reason);
            return None;
        }

        if network.is_known() || !network.security.is_secure() {
            self.notify(format!("Connecting to {}...", network.ssid));
            return self.connect(network, None);
        }

        self.notify(format!("Enter password for {}", network.ssid));
        self.input_mode = InputMode::Input {
            network,
            typed: Secret::for_typing(),
            answer: None,
        };
        None
    }

    /// Connects to `network` with the profile that it has to use.
    #[must_use]
    pub fn connect(&mut self, network: WifiNetwork, password: Option<Secret>) -> Option<Effect> {
        match self.profiles.wanted_for(&network) {
            Ok(wanted) => self.begin(Effect::Connect {
                network,
                wanted,
                password,
            }),
            Err(error) => {
                let message = format!("Error: Not connected: {error}");
                self.notify_error(message.clone());
                self.add_log(message);
                None
            }
        }
    }

    pub fn show_wired_link_control_unavailable(&mut self) {
        if self.selected_wired_interface().is_none() {
            self.notify("No wired interface selected");
        } else {
            self.notify("Wired link control is not available");
        }
    }

    pub fn input_mode(&self) -> &InputMode {
        &self.input_mode
    }

    /// What was typed into the prompt. Empty if none is open.
    pub fn input_buffer(&self) -> &str {
        match &self.input_mode {
            InputMode::Input { typed, .. } => typed.expose(),
            _ => "",
        }
    }

    pub fn push_input_character(&mut self, character: char) {
        match &mut self.input_mode {
            InputMode::Input { typed, .. } => typed.push(character),
            InputMode::Edit { field, config, .. } => {
                if let Some(value) = edit_value_mut(config, *field) {
                    value.push(character);
                }
            }
            InputMode::Normal
            | InputMode::Confirm { .. }
            | InputMode::Keep { .. }
            | InputMode::Log { .. } => {}
        }
    }

    pub fn delete_input_character(&mut self) {
        match &mut self.input_mode {
            InputMode::Input { typed, .. } => {
                typed.pop();
            }
            InputMode::Edit { field, config, .. } => {
                if let Some(value) = edit_value_mut(config, *field) {
                    value.pop();
                }
            }
            InputMode::Normal
            | InputMode::Confirm { .. }
            | InputMode::Keep { .. }
            | InputMode::Log { .. } => {}
        }
    }

    /// Enter in the prompt. If the running action has asked, this gives it the passphrase, and it
    /// goes on connecting. Otherwise this connects to the network that the prompt is about.
    #[must_use]
    pub fn submit_password(&mut self) -> Option<Effect> {
        let InputMode::Input { typed, answer, .. } = &self.input_mode else {
            return None;
        };
        if answer.is_some() && typed.expose().is_empty() {
            // The prompt opens by itself, so this can be an Enter from before. iwd would refuse
            // an empty one, and then not ask again next time.
            self.notify("The password is empty");
            return None;
        }
        // Always possible if the action has asked, because that is what makes netui busy.
        if answer.is_none() && self.is_busy() {
            self.show_wait_message();
            return None;
        }
        let InputMode::Input {
            network,
            typed,
            answer,
        } = std::mem::replace(&mut self.input_mode, InputMode::Normal)
        else {
            return None;
        };

        self.notify(format!("Connecting to {}...", network.ssid));
        match answer {
            Some(answer) => {
                // Nobody takes it if the time is already over. It is wiped then as well.
                let _ = answer.0.try_send(typed);
                None
            }
            None => self.connect(network, Some(typed)),
        }
    }

    /// Whether the open prompt is a question of the running action.
    pub fn action_asks_for_password(&self) -> bool {
        matches!(
            &self.input_mode,
            InputMode::Input {
                answer: Some(_),
                ..
            }
        )
    }

    /// Closes the prompt and wipes what was typed. If the running action has asked, this cancels
    /// it, and the action says what comes of it.
    #[must_use]
    pub fn cancel_password_input(&mut self) -> Option<Effect> {
        if !matches!(&self.input_mode, InputMode::Input { .. }) {
            return None;
        }
        if self.action_asks_for_password() {
            self.close_password_question();
            self.cancel_action()
        } else {
            self.input_mode = InputMode::Normal;
            self.notify("Connection canceled");
            None
        }
    }

    /// Closes the prompt if the running action has asked, and wipes what was typed.
    fn close_password_question(&mut self) {
        if self.action_asks_for_password() {
            self.input_mode = InputMode::Normal;
        }
    }

    /// Closes whatever the running action has asked.
    fn close_questions(&mut self) {
        self.close_keep_question();
        self.close_password_question();
    }

    /// Asks whether to forget the selected network, if there is something to forget.
    pub fn forget_selected_network(&mut self) {
        if self.active_pane != ActivePane::Wifi {
            self.notify("d works only in the Network Connections pane");
            return;
        }

        let message = match self.selected_connection() {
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
        self.notify(message);
    }

    #[must_use]
    pub fn submit_confirmation(&mut self) -> Option<Effect> {
        let InputMode::Confirm { action, network } = &self.input_mode else {
            return None;
        };
        let (action, network) = (*action, network.clone());

        self.input_mode = InputMode::Normal;
        let effect = match action {
            ConfirmAction::Disconnect => {
                self.notify(format!("Disconnecting from {}...", network.ssid));
                Effect::Disconnect { network }
            }
            ConfirmAction::Forget => {
                self.notify(format!("Forgetting network {}...", network.ssid));
                Effect::Forget { network }
            }
        };
        self.begin(effect)
    }

    pub fn cancel_confirmation(&mut self) {
        if let InputMode::Confirm { action, .. } = &self.input_mode {
            self.notify(format!("{} canceled", action.label()));
            self.input_mode = InputMode::Normal;
        }
    }

    /// Answers the question of [`InputMode::Keep`]. The action says what comes of it.
    pub fn answer_keep_question(&mut self, keep: bool) {
        if !matches!(self.input_mode, InputMode::Keep { .. }) {
            return;
        }
        if let InputMode::Keep { answer, .. } =
            std::mem::replace(&mut self.input_mode, InputMode::Normal)
        {
            // Nobody takes it if the time is already over.
            let _ = answer.0.try_send(keep);
        }
        self.notify(if keep {
            "Keeping the profile..."
        } else {
            "Undoing the profile..."
        });
    }

    fn close_keep_question(&mut self) {
        if matches!(self.input_mode, InputMode::Keep { .. }) {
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

        let message = format!("{} canceled: {} {reason}", action.label(), network.ssid);
        self.notify(message);
        self.input_mode = InputMode::Normal;
    }

    pub fn begin_config_edit(&mut self) -> Option<ConfigTarget> {
        if self.is_busy() {
            self.show_wait_message();
            return None;
        }

        let Some(target) = self.selected_config_target() else {
            self.notify("Select an Ethernet or Wi-Fi connection first");
            return None;
        };

        if let ConfigTarget::Ethernet { interface } = &target
            && let Err(error) = InterfaceName::new(interface)
        {
            self.notify_error(format!("Error: {error}"));
            return None;
        }

        self.input_mode = InputMode::Edit {
            config: self.profiles.config(&target),
            target: target.clone(),
            field: ConfigField::Method,
        };
        self.notify(format!("Configure profile for {}", target.display_name()));
        Some(target)
    }

    #[cfg(test)]
    pub fn wifi_config(&self, network: &WifiNetwork) -> WifiConfig {
        self.profiles.config(&ConfigTarget::wifi(network))
    }

    #[cfg(test)]
    pub fn wanted_profile(&self, network: &WifiNetwork) -> crate::model::WantedProfile {
        self.profiles.wanted_for(network).expect("a valid profile")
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

    /// What the editor holds. The defaults if it is closed.
    pub fn edit_config(&self) -> &WifiConfig {
        static CLOSED: LazyLock<WifiConfig> = LazyLock::new(WifiConfig::default);
        match &self.input_mode {
            InputMode::Edit { config, .. } => config,
            _ => &CLOSED,
        }
    }

    fn edit_config_mut(&mut self) -> Option<&mut WifiConfig> {
        match &mut self.input_mode {
            InputMode::Edit { config, .. } => Some(config),
            _ => None,
        }
    }

    pub fn toggle_edit_method(&mut self) {
        let Some(config) = self.edit_config_mut() else {
            return;
        };
        config.ipv4_method = match config.ipv4_method {
            Ipv4Method::Dhcp => Ipv4Method::Static,
            Ipv4Method::Static => Ipv4Method::Dhcp,
        };
    }

    pub fn cycle_edit_dot_mode(&mut self, backwards: bool) {
        let Some(config) = self.edit_config_mut() else {
            return;
        };
        config.dns_over_tls = match (config.dns_over_tls, backwards) {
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
        if let InputMode::Edit { field, config, .. } = &mut self.input_mode {
            *field = next_config_field(*field, config.ipv4_method);
        }
    }

    pub fn previous_config_field(&mut self) {
        if let InputMode::Edit { field, config, .. } = &mut self.input_mode {
            *field = previous_config_field(*field, config.ipv4_method);
        }
    }

    /// The network that `target` is about, if the list shows it as connected.
    fn connected_network(&self, target: &ConfigTarget) -> Option<&WifiNetwork> {
        let mut networks = self.wifi_networks.iter();
        networks.find(|network| network.connected && ConfigTarget::wifi(network) == *target)
    }

    /// Enter in the editor, which closes if the profile is accepted. For Ethernet and the network
    /// that is connected, the profile is applied at once.
    #[must_use]
    pub fn submit_config(&mut self) -> Option<Effect> {
        let InputMode::Edit { target, config, .. } = &self.input_mode else {
            return None;
        };

        let target = target.clone();
        let mut config = config.clone();
        config.ip_address = config.ip_address.trim().to_owned();
        config.gateway = config.gateway.trim().to_owned();
        config.dns_servers = config.dns_servers.trim().to_owned();

        if let Err(error) = config.validate() {
            self.notify_error(format!("Error: {error}"));
            return None;
        }

        self.input_mode = InputMode::Normal;
        let connected = self.connected_network(&target).cloned();
        if connected.is_none() && matches!(target, ConfigTarget::Wifi { .. }) {
            // Begins with what a narrow footer must not cut off.
            let message = "Profile saved, not in use until you connect again";
            self.profiles.save(target, config);
            self.notify(message);
            self.add_log(message.into());
            return None;
        }
        self.notify(format!(
            "Applying the profile of {}...",
            target.display_name()
        ));
        self.profiles.save_once_kept(SavedProfile {
            target,
            config,
            connected,
        });
        let wanted = self.profiles.to_apply()?;
        self.begin(Effect::Apply(wanted))
    }

    pub fn cancel_config_edit(&mut self) {
        if matches!(&self.input_mode, InputMode::Edit { .. }) {
            self.input_mode = InputMode::Normal;
            self.notify("Profile editing canceled");
        }
    }

    /// May hold raw SSIDs and D-Bus errors. Sanitize it before drawing it.
    pub fn status_message(&self) -> &str {
        match self.status.shown() {
            Some(status) => &status.text,
            None if self.wifi_off => "Wi-Fi turned off",
            None if self.reported => "Ready",
            None => "Waiting for backend updates",
        }
    }

    pub fn status_is_error(&self) -> bool {
        self.status.shown().is_some_and(|status| status.is_error)
    }

    pub fn add_log(&mut self, message: String) {
        self.status.add_log(message);
    }

    /// Oldest first.
    pub fn logs(&self) -> impl Iterator<Item = &str> {
        self.status.logs()
    }

    pub fn open_log(&mut self) {
        self.input_mode = InputMode::Log { scroll: 0 };
    }

    pub fn close_log(&mut self) {
        if matches!(self.input_mode, InputMode::Log { .. }) {
            self.input_mode = InputMode::Normal;
        }
    }

    /// Positive `rows` go back to older entries.
    pub fn scroll_log(&mut self, rows: isize) {
        if let InputMode::Log { scroll } = &mut self.input_mode {
            *scroll = scroll.saturating_add_signed(rows);
        }
    }

    /// Keeps the scroll position within `hidden`, the rows that do not fit on the screen,
    /// and returns it. Only drawing knows that number.
    pub fn clamp_log_scroll(&mut self, hidden: usize) -> usize {
        let InputMode::Log { scroll } = &mut self.input_mode else {
            return 0;
        };
        *scroll = (*scroll).min(hidden);
        *scroll
    }

    /// Whether the footer shows the scan instead of [`Self::status_message`], which is back once
    /// the scan is over. What is new comes first, and so does what a running action says for as
    /// long as it runs.
    pub fn shows_scan(&self, now: Instant) -> bool {
        self.wifi_scanning
            && self.status.shown().is_none_or(|status| {
                !self.is_busy() && now.saturating_duration_since(status.since) >= NEWS_DURATION
            })
    }

    /// What the screen shows at `now` and changes without an event or a key: whether the footer
    /// shows a scan, and the countdown of an open question. Whatever else is drawn with the time
    /// has to be in here too, or it would only change with the next event.
    pub fn shown_by_clock(&self, now: Instant) -> (bool, Option<u64>) {
        let countdown = match &self.input_mode {
            InputMode::Keep { question, .. } => Some(question.seconds_left(now)),
            _ => None,
        };
        (self.shows_scan(now), countdown)
    }

    /// Whether an action is running, which blocks others. A scan does not: iwd takes requests
    /// during one.
    pub fn is_busy(&self) -> bool {
        self.running_action.is_some()
    }

    /// Makes netui busy until the next [`BackendEvent::ActionCompleted`], of which an action sends
    /// exactly one, see [`crate::actions::Actions::start`]. Returns false if something else is still
    /// running. Then no other action may start.
    #[must_use]
    pub fn begin_action(&mut self) -> bool {
        if self.is_busy() {
            self.show_wait_message();
            return false;
        }
        self.running_action = Some(RunningAction::default());
        true
    }

    /// Returns `action`, which is to be run now, unless another is running.
    #[must_use]
    pub fn begin(&mut self, action: Effect) -> Option<Effect> {
        self.begin_action().then_some(action)
    }

    /// Tells the actions apart: how many had ended when the running one began, or else how many
    /// have ended.
    pub fn action_number(&self) -> u64 {
        *self.actions_ended.borrow()
    }

    /// Asks the running action to stop. It goes on until it reports back, because a new one
    /// could otherwise be hit by what is left of it.
    #[must_use]
    pub fn cancel_action(&mut self) -> Option<Effect> {
        let action = self.running_action.as_mut()?;
        if std::mem::replace(&mut action.is_canceled, true) {
            return None;
        }
        self.notify("Canceling...");
        Some(Effect::Cancel)
    }

    pub fn show_wait_message(&mut self) {
        self.notify("Please wait...");
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// What has come of [`Effect::Quit`]. netui does not quit before a mode on trial is kept or
    /// undone. On a link that networkd does not manage, nobody else would undo it.
    pub fn quit(&mut self, ending: Ending) {
        match ending {
            Ending::Now { last_words } => {
                self.should_quit = true;
                // A `q` right after the second Ctrl-C has nothing to say, and must not hide what that
                // one had.
                self.last_words = last_words.or(self.last_words.take());
            }
            Ending::OnceUndone if self.is_quitting => {}
            Ending::OnceUndone => {
                self.is_quitting = true;
                // Does nothing if the user has just answered. That answer still counts.
                self.answer_keep_question(false);
                if let Some(action) = &mut self.running_action {
                    action.is_canceled = true;
                }
                self.notify("Quitting once the DoT mode is undone. Ctrl-C quits at once");
            }
        }
    }

    /// Whether netui still waits for something before it quits.
    pub fn is_quitting(&self) -> bool {
        self.is_quitting
    }

    /// What the user has to know after netui has ended. To be asked once it should quit.
    pub fn take_last_words(&mut self) -> Option<String> {
        self.last_words.take()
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

    /// Also ends a scan, because nobody is left to say that it is over.
    fn clear_wifi_networks(&mut self) {
        self.wifi_scanning = false;
        self.wifi_networks.clear();
        self.cancel_outdated_confirmation();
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
}

fn edit_value_mut(config: &mut WifiConfig, field: ConfigField) -> Option<&mut String> {
    match field {
        ConfigField::IpAddress => Some(&mut config.ip_address),
        ConfigField::Gateway => Some(&mut config.gateway),
        ConfigField::Dns => Some(&mut config.dns_servers),
        ConfigField::Method | ConfigField::DnsOverTls => None,
    }
}

impl ConfigTarget {
    fn wifi(network: &WifiNetwork) -> Self {
        Self::Wifi {
            interface: network.objects.interface.clone(),
            ssid: network.ssid_bytes.clone(),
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
    use netui_helper::DnsOverTlsMode;
    use tokio::sync::mpsc;

    use super::{Answer, App, ConfigField};
    use crate::{
        behavior_tests::{known, list_networks, open},
        event::{BackendEvent, Source},
        model::{ConfigTarget, Ipv4Method, WifiConfig},
    };

    #[test]
    fn answers_are_the_same_only_for_one_question() {
        let (sender, _answers) = mpsc::channel::<bool>(1);
        let (other, _others) = mpsc::channel::<bool>(1);

        assert_eq!(Answer(sender.clone()), Answer(sender.clone()));
        assert_ne!(Answer(sender), Answer(other));
    }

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
        let mut app = App::new();
        list_networks(&mut app, vec![open("guest", 80)]);

        assert_eq!(
            app.begin_config_edit(),
            Some(ConfigTarget::Wifi {
                interface: "wlan0".into(),
                ssid: "guest".into(),
            })
        );
        assert_eq!(app.edit_config().ipv4_method, Ipv4Method::Dhcp);
        app.next_config_field();
        assert_eq!(app.edit_field(), Some(ConfigField::Dns));
    }

    #[test]
    fn profile_edits_are_stored_in_the_session() {
        let mut app = App::new();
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
        assert_eq!(app.submit_config(), None);
        assert_eq!(
            app.status_message(),
            "Profile saved, not in use until you connect again"
        );
        assert_eq!(
            app.wifi_config(&known("saved", 80)).ipv4_method,
            Ipv4Method::Static
        );
    }

    #[test]
    fn eduroam_defaults_to_dhcp_with_dot_disabled() {
        let app = App::new();
        let config = app.wifi_config(&known("EDUROAM", 80));

        assert_eq!(config.ipv4_method, Ipv4Method::Dhcp);
        assert_eq!(config.dns_over_tls, DnsOverTlsMode::Off);
    }

    #[test]
    fn wifi_turning_off_preserves_wired_connections_without_an_error() {
        let mut app = App::new();
        list_networks(&mut app, vec![open("guest", 80)]);

        assert_eq!(app.apply_backend_event(BackendEvent::WifiTurnedOff), None);

        assert!(app.wifi_networks().is_empty());
        assert!(!app.status_is_error());
        assert_eq!(app.status_message(), "Wi-Fi turned off");
    }

    #[test]
    fn every_log_entry_is_sanitized() {
        const HOSTILE: &str = "a\u{1b}]0;owned\u{7}\n\u{9b}2J\u{202e}b";
        const SHOWN: &str = "a�]0;owned���2J�b";
        let mut app = App::new();

        for event in [
            BackendEvent::ActionCompleted(Ok(HOSTILE.into())),
            BackendEvent::ActionCompleted(Err(HOSTILE.into())),
            BackendEvent::Failed {
                source: Source::Networkd,
                error: HOSTILE.into(),
            },
            BackendEvent::Log(HOSTILE.into()),
        ] {
            assert_eq!(app.apply_backend_event(event), None);
        }

        let error = format!("Error: {SHOWN}");
        let failure = format!("[networkd] {error}");
        assert_eq!(
            app.logs().collect::<Vec<_>>(),
            [SHOWN, &error, &failure, SHOWN]
        );
    }

    #[test]
    fn toggling_ipv6_updates_the_status_message() {
        let mut app = App::new();

        assert!(!app.show_ipv6());
        app.toggle_show_ipv6();
        assert!(app.show_ipv6());
        assert_eq!(app.status_message(), "IPv6 display: enabled");

        app.toggle_show_ipv6();
        assert!(!app.show_ipv6());
        assert_eq!(app.status_message(), "IPv6 display: disabled");
    }
}
