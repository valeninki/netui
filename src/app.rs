use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::LazyLock,
    time::{Duration, Instant},
};

use netui_helper::{InterfaceName, Profile};
use ratatui::widgets::ListState;
use tokio::{
    sync::{mpsc, watch},
    task::AbortHandle,
};
use zbus::OwnedObjectPath;

use crate::{
    backend::{
        bus::{Bus, Cancel, CancelHandle},
        resolved::ChangedAdapters,
        stored,
        unkept::UnkeptModes,
    },
    event::{BackendEvent, KeepQuestion, Source, StoredProfile},
    model::{
        ConfigError, ConfigTarget, Ipv4Method, NetworkId, NetworkInterface, WifiConfig, WifiNetwork,
    },
    secret::Secret,
    text::sanitize,
};

pub const BACKEND_EVENT_CHANNEL_CAPACITY: usize = 64;

/// The oldest entries are dropped beyond this.
const LOG_CAPACITY: usize = 200;

/// How long a message keeps the footer from showing a scan. Long enough to read it.
pub const NEWS_DURATION: Duration = Duration::from_secs(5);

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::Wifi => "Wi-Fi",
            Self::WifiScan => "Wi-Fi scan",
            Self::Networkd => "networkd",
        }
    }
}

/// Something the footer can say.
#[derive(Debug)]
struct Status {
    text: String,
    is_error: bool,
    /// Higher for what appeared later.
    order: u64,
    since: Instant,
}

/// What the user has done before the profiles on disk were read.
#[derive(Debug, Default)]
struct Touched {
    targets: HashSet<ConfigTarget>,
    /// Networks that were forgotten, on one adapter or on all.
    forgotten: Vec<(Vec<u8>, Option<String>)>,
}

impl Touched {
    fn has(&self, target: &ConfigTarget) -> bool {
        self.targets.contains(target)
            || (self.forgotten.iter())
                .any(|(ssid, interface)| is_forgotten(target, ssid, interface))
    }
}

/// Whether `target` is for a network that was forgotten on `interface`, or on every adapter.
fn is_forgotten(target: &ConfigTarget, ssid: &[u8], interface: &Option<String>) -> bool {
    matches!(target, ConfigTarget::Wifi { ssid: name, .. } if name == ssid)
        && interface
            .as_ref()
            .is_none_or(|only| target.interface() == only)
}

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

/// What a link has to use, on Wi-Fi while it is connected to one network.
#[derive(Debug, Clone)]
pub struct WantedProfile {
    pub target: ConfigTarget,
    pub profile: Profile,
    /// The network that stays connected while its profile is applied at once. `None` on Ethernet,
    /// and for a network that netui joins.
    pub connected: Option<WifiNetwork>,
    /// The one that was kept before, if netui knows it.
    pub kept: Option<Profile>,
    /// Whether it has to be applied and kept first.
    pub is_changed: bool,
    /// Nobody has saved anything for the network, and an undo has failed or may have. So it is not
    /// known what the link uses, and netui leaves it alone.
    pub is_uncertain: bool,
    /// The user has saved the default settings, but netui does not know what was kept before it
    /// was started, if that was a mode or a profile that it could not read. So it has to look
    /// whether `is_changed` is true.
    pub may_replace: bool,
    /// Whether the user has saved it. Otherwise it is netui's own choice for the network.
    pub is_chosen: bool,
    /// If nothing was saved for this adapter: another one with settings for this network.
    pub elsewhere: Option<String>,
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

/// What the user has saved for a link that uses it at once.
struct SavedProfile {
    target: ConfigTarget,
    config: WifiConfig,
    /// See [`WantedProfile::connected`].
    connected: Option<WifiNetwork>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SelectedNetworkAction {
    Connect {
        network: WifiNetwork,
        /// `None` if the user was not asked for one yet.
        password: Option<Secret>,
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
    running_action: Option<CancelHandle>,
    actions_ended: watch::Sender<u64>,
    /// The last connection or disconnection on each adapter. After its action has ended,
    /// it may still be setting the DNS policy.
    adapter_tasks: HashMap<OwnedObjectPath, AbortHandle>,
    changed_adapters: ChangedAdapters,
    unkept_modes: UnkeptModes,
    input_mode: InputMode,
    /// What the editor shows. For Ethernet and the network that is connected, only what was kept,
    /// or may have been, see [`BackendEvent::ProfileUnconfirmed`].
    session_profiles: HashMap<ConfigTarget, WifiConfig>,
    /// It becomes a session profile if it is kept, and is dropped when the action ends, so that the
    /// editor never shows a profile that was refused or undone.
    saved_profile: Option<SavedProfile>,
    /// See [`BackendEvent::ProfileKept`]. Without an entry, none was kept in this session, or it is
    /// removed again.
    kept_profiles: HashMap<ConfigTarget, Option<Profile>>,
    /// Until the profiles on disk are read.
    touched: Option<Touched>,
    /// The profiles were read while an action was running, so they are read again when it has
    /// ended. They show a change on trial then, and only the outcome of the action counts.
    must_read_again: bool,
    /// Quit as soon as the running action has ended.
    is_quitting: bool,
    should_quit: bool,
    /// What the user has to know after netui has ended.
    last_words: Option<String>,
    /// The result of the last action or key press.
    notice: Option<Status>,
    /// The error of each source that is failing.
    failures: HashMap<Source, Status>,
    /// Puts `notice` and `failures` in the order they appeared.
    statuses: u64,
    /// Whether a backend has told anything yet.
    reported: bool,
    wifi_off: bool,
    logs: VecDeque<String>,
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
            running_action: None,
            actions_ended: watch::Sender::new(0),
            adapter_tasks: HashMap::new(),
            changed_adapters: ChangedAdapters::default(),
            unkept_modes: UnkeptModes::default(),
            input_mode: InputMode::Normal,
            session_profiles: HashMap::new(),
            saved_profile: None,
            kept_profiles: HashMap::new(),
            touched: Some(Touched::default()),
            must_read_again: false,
            is_quitting: false,
            should_quit: false,
            last_words: None,
            notice: None,
            failures: HashMap::new(),
            statuses: 0,
            reported: false,
            wifi_off: false,
            logs: VecDeque::new(),
        }
    }

    pub fn bus(&self) -> Bus {
        self.bus.clone()
    }

    pub fn changed_adapters(&self) -> ChangedAdapters {
        self.changed_adapters.clone()
    }

    pub fn unkept_modes(&self) -> UnkeptModes {
        self.unkept_modes.clone()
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
                    self.notice.take_if(|notice| !notice.is_error);
                    self.add_log("[Wi-Fi] turned off".into());
                }
            }
            BackendEvent::WifiServiceLeft { stopped } => {
                self.clear_wifi_networks();
                self.wifi_off = false;
                // It does not work again. It only no longer matters.
                self.failures.remove(&Source::WifiScan);
                if let Some(service) = stopped {
                    self.notice.take_if(|notice| !notice.is_error);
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
                    return;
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
                    .is_none_or(CancelHandle::is_canceled)
                {
                    return;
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
            BackendEvent::ProfileKept { target, profile } => {
                self.touch(&target);
                if profile.is_some()
                    && let Some(saved) = self.saved_profile.take_if(|saved| saved.target == target)
                {
                    self.session_profiles.insert(target.clone(), saved.config);
                }
                self.kept_profiles.insert(target, profile);
            }
            BackendEvent::ProfileRemoved { target } => {
                self.touch(&target);
                self.kept_profiles.remove(&target);
            }
            BackendEvent::ProfilesRead { .. } if self.running_action.is_some() => {
                self.must_read_again = self.touched.is_some();
            }
            BackendEvent::ProfilesRead { found, notes } => self.read_profiles(found, notes),
            BackendEvent::NetworkForgotten {
                ssid,
                interface,
                uncertain,
            } => {
                if let Some(touched) = &mut self.touched {
                    touched.forgotten.push((ssid.clone(), interface.clone()));
                }
                let is_gone = |target: &ConfigTarget| is_forgotten(target, &ssid, &interface);
                self.session_profiles.retain(|target, _| !is_gone(target));
                self.kept_profiles.retain(|target, _| !is_gone(target));
                for interface in uncertain {
                    let ssid = ssid.clone();
                    self.kept_profiles
                        .insert(ConfigTarget::Wifi { interface, ssid }, None);
                }
            }
            BackendEvent::ProfileUnconfirmed { target } => {
                self.touch(&target);
                if let Some(saved) = self
                    .saved_profile
                    .take_if(|saved| saved.target == target && saved.connected.is_some())
                {
                    self.session_profiles.insert(target.clone(), saved.config);
                }
                self.kept_profiles.insert(target, None);
            }
            BackendEvent::ActionCompleted(result) => {
                self.close_questions();
                self.running_action = None;
                if std::mem::take(&mut self.must_read_again) {
                    stored::spawn(self.bus.clone(), self.backend_event_tx.clone());
                }
                self.saved_profile = None;
                self.actions_ended.send_modify(|ended| *ended += 1);

                match result {
                    Ok(status) => {
                        self.notify(status.clone());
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
            }
            BackendEvent::DnsOverTlsSet { pending, result } => match result {
                Ok(status) => {
                    self.add_log(format!("[DNS] {status}"));
                    if self
                        .notice
                        .as_ref()
                        .is_some_and(|notice| notice.text == pending)
                    {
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
    }

    fn status(&mut self, text: String, is_error: bool) -> Status {
        self.statuses += 1;
        Status {
            text,
            is_error,
            order: self.statuses,
            since: Instant::now(),
        }
    }

    fn notify(&mut self, message: impl Into<String>) {
        self.notice = Some(self.status(message.into(), false));
    }

    fn notify_error(&mut self, message: String) {
        self.notice = Some(self.status(message, true));
    }

    /// An error that only repeats is neither logged nor shown again, so that it does not
    /// keep replacing what has happened since.
    fn fail(&mut self, source: Source, error: String) {
        self.reported = true;
        let message = format!("Error: {error}");
        if self
            .failures
            .get(&source)
            .is_some_and(|failure| failure.text == message)
        {
            return;
        }

        self.add_log(format!("[{}] {message}", source.label()));
        let failure = self.status(message, true);
        self.failures.insert(source, failure);
    }

    fn recover(&mut self, source: Source) {
        if self.failures.remove(&source).is_some() {
            self.add_log(format!("[{}] working again", source.label()));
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

    pub fn toggle_selected_network(&mut self) -> Option<SelectedNetworkAction> {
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
            return Some(SelectedNetworkAction::Connect {
                network,
                password: None,
            });
        }

        self.notify(format!("Enter password for {}", network.ssid));
        self.input_mode = InputMode::Input {
            network,
            typed: Secret::for_typing(),
            answer: None,
        };
        None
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
    /// goes on connecting. Otherwise it returns the network to connect to, with the passphrase.
    pub fn submit_password(&mut self) -> Option<(WifiNetwork, Secret)> {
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
            None => Some((network, typed)),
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
    pub fn cancel_password_input(&mut self) {
        if !matches!(&self.input_mode, InputMode::Input { .. }) {
            return;
        }
        if self.action_asks_for_password() {
            self.cancel_action();
            self.close_password_question();
        } else {
            self.input_mode = InputMode::Normal;
            self.notify("Connection canceled");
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

    pub fn submit_confirmation(&mut self) -> Option<SelectedNetworkAction> {
        let InputMode::Confirm { action, network } = &self.input_mode else {
            return None;
        };
        let (action, network) = (*action, network.clone());

        self.input_mode = InputMode::Normal;
        Some(match action {
            ConfirmAction::Disconnect => {
                self.notify(format!("Disconnecting from {}...", network.ssid));
                SelectedNetworkAction::Disconnect { network }
            }
            ConfirmAction::Forget => {
                self.notify(format!("Forgetting network {}...", network.ssid));
                SelectedNetworkAction::Forget { network }
            }
        })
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
            config: self.session_profile(&target),
            target: target.clone(),
            field: ConfigField::Method,
        };
        self.notify(format!("Configure profile for {}", target.display_name()));
        Some(target)
    }

    pub fn wifi_config(&self, network: &WifiNetwork) -> WifiConfig {
        self.session_profile(&ConfigTarget::wifi(network))
    }

    pub fn wanted_profile(&self, network: &WifiNetwork) -> Result<WantedProfile, ConfigError> {
        let target = ConfigTarget::wifi(network);
        let profile = self.wifi_config(network).profile()?;
        let is_chosen = self.session_profiles.contains_key(&target);
        Ok(WantedProfile {
            elsewhere: (!is_chosen)
                .then(|| self.adapter_with_settings(network))
                .flatten(),
            ..self.wanted(target, profile, is_chosen)
        })
    }

    /// What [`Self::submit_config`] has left to be applied at once, if anything.
    pub fn profile_to_apply(&self) -> Option<WantedProfile> {
        let saved = self.saved_profile.as_ref()?;
        let profile = saved.config.profile().ok()?;
        Some(WantedProfile {
            connected: saved.connected.clone(),
            ..self.wanted(saved.target.clone(), profile, true)
        })
    }

    fn wanted(&self, target: ConfigTarget, profile: Profile, is_chosen: bool) -> WantedProfile {
        let kept = self.kept_profiles.get(&target);
        let is_uncertain =
            !is_chosen && matches!(kept, Some(None)) && profile == Profile::default();
        WantedProfile {
            is_uncertain,
            may_replace: is_chosen && kept.is_none() && profile == Profile::default(),
            is_changed: match kept {
                Some(kept) => !is_uncertain && kept.as_ref() != Some(&profile),
                None => profile != Profile::default(),
            },
            kept: kept.cloned().flatten(),
            connected: None,
            elsewhere: None,
            is_chosen,
            profile,
            target,
        }
    }

    /// An adapter other than that of `network` with settings for a network of that name.
    fn adapter_with_settings(&self, network: &WifiNetwork) -> Option<String> {
        self.session_profiles.iter().find_map(|(target, config)| {
            let ConfigTarget::Wifi { interface, ssid } = target else {
                return None;
            };
            let is_other = *ssid == network.ssid_bytes
                && *interface != network.objects.interface
                && config.profile().ok()? != Profile::default();
            is_other.then(|| interface.clone())
        })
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
        use crate::backend::DnsOverTlsMode;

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

    /// Whether the profile was accepted. For Ethernet and the network that is connected, it still
    /// has to be applied, see [`Self::profile_to_apply`].
    pub fn submit_config(&mut self) -> bool {
        let InputMode::Edit { target, config, .. } = &self.input_mode else {
            return false;
        };

        let target = target.clone();
        let mut config = config.clone();
        config.ip_address = config.ip_address.trim().to_owned();
        config.gateway = config.gateway.trim().to_owned();
        config.dns_servers = config.dns_servers.trim().to_owned();

        if let Err(error) = config.validate() {
            self.notify_error(format!("Error: {error}"));
            return false;
        }

        self.input_mode = InputMode::Normal;
        let connected = self.connected_network(&target).cloned();
        if connected.is_none() && matches!(target, ConfigTarget::Wifi { .. }) {
            // Begins with what a narrow footer must not cut off.
            let message = "Profile saved, not in use until you connect again";
            self.touch(&target);
            self.session_profiles.insert(target, config);
            self.notify(message);
            self.add_log(message.into());
        } else {
            self.notify(format!(
                "Applying the profile of {}...",
                target.display_name()
            ));
            self.saved_profile = Some(SavedProfile {
                target,
                config,
                connected,
            });
        }
        true
    }

    pub fn cancel_config_edit(&mut self) {
        if matches!(&self.input_mode, InputMode::Edit { .. }) {
            self.input_mode = InputMode::Normal;
            self.notify("Profile editing canceled");
        }
    }

    /// The newest of the last notice and the errors that still hold.
    fn shown_status(&self) -> Option<&Status> {
        self.notice
            .iter()
            .chain(self.failures.values())
            .max_by_key(|status| status.order)
    }

    /// May hold raw SSIDs and D-Bus errors. Sanitize it before drawing it.
    pub fn status_message(&self) -> &str {
        match self.shown_status() {
            Some(status) => &status.text,
            None if self.wifi_off => "Wi-Fi turned off",
            None if self.reported => "Ready",
            None => "Waiting for backend updates",
        }
    }

    pub fn status_is_error(&self) -> bool {
        self.shown_status().is_some_and(|status| status.is_error)
    }

    /// Logs exist only to be read, so they are stored sanitized.
    pub fn add_log(&mut self, message: String) {
        self.logs.push_back(sanitize(&message));
        if self.logs.len() > LOG_CAPACITY {
            self.logs.pop_front();
        }
    }

    /// Oldest first.
    pub fn logs(&self) -> impl Iterator<Item = &str> {
        self.logs.iter().map(String::as_str)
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
            && self.shown_status().is_none_or(|status| {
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

    /// `None` if something else is still running. Otherwise the caller has to send exactly
    /// one [`BackendEvent::ActionCompleted`].
    pub fn begin_backend_action(&mut self) -> Option<Cancel> {
        if self.is_busy() {
            self.show_wait_message();
            return None;
        }

        let (handle, cancel) = Cancel::new();
        self.running_action = Some(handle);
        Some(cancel)
    }

    /// Asks the running action to stop. It goes on until it reports back, because a new one
    /// could otherwise be hit by what is left of it.
    pub fn cancel_action(&mut self) {
        if let Some(action) = &self.running_action
            && !action.is_canceled()
        {
            action.cancel();
            self.notify("Canceling...");
        }
    }

    /// Ends what is left of the previous connection or disconnection on `adapter`, so that
    /// its DNS policy cannot replace the one that `task` sets.
    pub fn replace_adapter_task(&mut self, adapter: OwnedObjectPath, task: AbortHandle) {
        // Its action has ended, or `task` could not have started. What is left is the policy.
        if let Some(previous) = self.adapter_tasks.insert(adapter, task)
            && !previous.is_finished()
        {
            previous.abort();
            self.add_log("[DNS] Stopped waiting for DoT because of a new action".into());
        }
    }

    /// The last connection or disconnection on `adapter`, see [`Self::replace_adapter_task`].
    pub fn adapter_task(&self, adapter: &OwnedObjectPath) -> Option<AbortHandle> {
        self.adapter_tasks.get(adapter).cloned()
    }

    /// The same for every other adapter.
    pub fn other_adapter_tasks(&self, adapter: &OwnedObjectPath) -> Vec<AbortHandle> {
        let tasks = self.adapter_tasks.iter();
        let others = tasks.filter(|(other, _)| *other != adapter);
        others.map(|(_, task)| task.clone()).collect()
    }

    pub fn show_wait_message(&mut self) {
        self.notify("Please wait...");
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Quits, but not before a mode on trial is kept or undone. On a link that networkd does not
    /// manage, nobody else would undo it.
    pub fn quit(&mut self) {
        if !self.unkept_modes.close() {
            self.should_quit = true;
            return;
        }
        if self.is_quitting {
            return;
        }
        self.is_quitting = true;
        // Does nothing if the user has just answered. That answer still counts.
        self.answer_keep_question(false);
        if let Some(action) = &self.running_action {
            action.cancel();
        }
        self.notify("Quitting once the DoT mode is undone. Ctrl-C quits at once");
    }

    /// Whether netui still waits for something before it quits.
    pub fn is_quitting(&self) -> bool {
        self.is_quitting
    }

    /// Does not wait any longer. The next start of netui does what is left.
    pub fn quit_at_once(&mut self) {
        self.should_quit = true;
        self.last_words = self.unkept_modes.left_behind();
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

    /// Remembers that the user has done something for `target`, which the profiles on disk must
    /// not overwrite. Only until they are read.
    fn touch(&mut self, target: &ConfigTarget) {
        if let Some(touched) = &mut self.touched {
            touched.targets.insert(target.clone());
        }
    }

    /// Takes the profiles that were kept before netui was started, unless the user has done
    /// something for the same target since. Only the first time.
    fn read_profiles(&mut self, found: Vec<StoredProfile>, notes: Vec<String>) {
        let Some(touched) = self.touched.take() else {
            return;
        };
        for note in notes {
            self.add_log(note);
        }
        for StoredProfile {
            target,
            profile,
            config,
        } in found
        {
            if touched.has(&target) {
                continue;
            }
            self.session_profiles.insert(target.clone(), config);
            self.kept_profiles.insert(target, Some(profile));
        }
    }

    fn session_profile(&self, target: &ConfigTarget) -> WifiConfig {
        self.session_profiles
            .get(target)
            .cloned()
            .unwrap_or_else(|| match target {
                ConfigTarget::Wifi { .. } => self.default_wifi_config(&target.display_name()),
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
    use tokio::sync::mpsc;

    use super::{Answer, App, ConfigField};
    use crate::{
        backend::{DnsOverTlsMode, bus::Bus},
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
        let mut app = App::new(Bus::default());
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
        app.apply_backend_event(BackendEvent::Failed {
            source: Source::Networkd,
            error: HOSTILE.into(),
        });
        app.apply_backend_event(BackendEvent::Log(HOSTILE.into()));

        let error = format!("Error: {SHOWN}");
        let failure = format!("[networkd] {error}");
        assert_eq!(app.logs, [SHOWN, &error, &failure, SHOWN]);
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
