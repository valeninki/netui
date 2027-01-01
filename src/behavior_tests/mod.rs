//! Tests that pin what netui does today, ahead of the refactor in `AUDIT.md`.
//!
//! A test whose name starts with a finding ID (`b1_`, `s1_`, ...) asserts behavior that
//! the audit calls a bug. The commit that fixes the finding must change that test.

mod config;
mod confirm;
mod connected_profiles;
mod core_dumps;
mod dns_over_tls;
mod drawing;
mod ethernet_profiles;
mod forgetting;
mod hangup;
mod iwd_backend;
mod kept;
mod keys;
mod log_view;
mod memory;
mod mock_bus;
mod networkd_backend;
mod password_question;
mod profiles;
mod quitting;
mod render;
mod selection;
mod session;
mod soak;
mod status;
mod stored_profiles;
mod unkept;
mod unknown_header;
mod unresponsive;
mod wifi_listener;
mod wpa_supplicant_backend;

use std::net::IpAddr;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use netui_helper::Profile;
use zbus::OwnedObjectPath;

use crate::{
    app::App,
    event::{BackendEvent, Effect},
    input::handle_terminal_event,
    model::{
        ConfigTarget, NetworkInterface, NetworkObjects, OperationalState, WantedProfile,
        WifiNetwork, WifiSecurity, WifiService,
    },
};

/// An `App` that is driven by key presses. What it wants done is only written down.
struct Harness {
    app: App,
    effects: Vec<Effect>,
}

impl Harness {
    fn new() -> Self {
        Self {
            app: App::new(),
            effects: Vec::new(),
        }
    }

    fn with_networks(networks: Vec<WifiNetwork>) -> Self {
        let mut harness = Self::new();
        harness.networks(networks);
        harness
    }

    fn event(&mut self, event: Event) {
        let effect = handle_terminal_event(&mut self.app, event);
        self.effects.extend(effect);
    }

    fn press(&mut self, code: KeyCode) {
        self.event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn type_text(&mut self, text: &str) {
        for character in text.chars() {
            self.press(KeyCode::Char(character));
        }
    }

    fn quits(&self) -> bool {
        let mut effects = self.effects.iter();
        effects.any(|effect| matches!(effect, Effect::Quit { .. }))
    }

    fn apply(&mut self, event: BackendEvent) {
        self.effects.extend(self.app.apply_backend_event(event));
    }

    fn networks(&mut self, networks: Vec<WifiNetwork>) {
        list_networks(&mut self.app, networks);
    }

    fn interfaces(&mut self, interfaces: Vec<NetworkInterface>) {
        self.apply(BackendEvent::InterfacesUpdated(interfaces));
    }

    fn selected_wifi_row(&mut self) -> Option<usize> {
        self.app.wifi_list_state().selected()
    }

    fn selected_interface_row(&mut self) -> Option<usize> {
        self.app.interface_list_state().selected()
    }
}

/// A list that was read after the last action.
pub(crate) fn list_networks(app: &mut App, networks: Vec<WifiNetwork>) {
    let actions_seen = *app.actions_ended().borrow();
    let effect = app.apply_backend_event(BackendEvent::WifiNetworksUpdated {
        networks,
        actions_seen,
    });
    assert_eq!(effect, None);
}

/// The effect of connecting to a network that nobody has saved a profile for.
fn connect(network: WifiNetwork, password: Option<&str>) -> Effect {
    Effect::Connect {
        wanted: WantedProfile {
            target: ConfigTarget::Wifi {
                interface: network.objects.interface.clone(),
                ssid: network.ssid_bytes.clone(),
            },
            profile: Profile::default(),
            connected: None,
            kept: None,
            is_changed: false,
            is_uncertain: false,
            may_replace: false,
            is_chosen: false,
            elsewhere: None,
        },
        network,
        password: password.map(Into::into),
    }
}

/// The path of a made-up object. No test here sends it to a bus.
fn test_path(kind: &str, name: &str) -> OwnedObjectPath {
    let name: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("/{kind}/_{name}").try_into().expect("object path")
}

/// An unknown WPA personal network.
pub(crate) fn secured(ssid: &str, signal_strength: u8) -> WifiNetwork {
    WifiNetwork {
        ssid: ssid.into(),
        ssid_bytes: ssid.into(),
        signal_strength,
        security: WifiSecurity::WpaPersonal,
        connected: false,
        objects: NetworkObjects {
            service: WifiService::Iwd,
            adapter: test_path("adapter", "1"),
            interface: "wlan0".into(),
            network: test_path("network", ssid),
            profile: None,
        },
    }
}

pub(crate) fn open(ssid: &str, signal_strength: u8) -> WifiNetwork {
    let mut network = WifiNetwork {
        security: WifiSecurity::Open,
        ..secured(ssid, signal_strength)
    };
    network.objects.network = test_path("open_network", ssid);
    network
}

pub(crate) fn known(ssid: &str, signal_strength: u8) -> WifiNetwork {
    let mut network = secured(ssid, signal_strength);
    network.objects.profile = Some(test_path("profile", ssid));
    network
}

pub(crate) fn connected(ssid: &str, signal_strength: u8) -> WifiNetwork {
    WifiNetwork {
        connected: true,
        ..known(ssid, signal_strength)
    }
}

fn interface(name: &str, addresses: &[&str]) -> NetworkInterface {
    NetworkInterface {
        name: name.into(),
        operational_state: OperationalState::Routable,
        carrier: true,
        ip_addresses: addresses
            .iter()
            .map(|address| address.parse::<IpAddr>().expect("test address"))
            .collect(),
        is_wired: false,
        is_wireless: false,
        is_loopback: false,
    }
}

fn ethernet(name: &str) -> NetworkInterface {
    NetworkInterface {
        is_wired: true,
        ..interface(name, &[])
    }
}

fn loopback() -> NetworkInterface {
    NetworkInterface {
        operational_state: OperationalState::Carrier,
        is_loopback: true,
        ..interface("lo", &["127.0.0.1"])
    }
}
