//! Tests that pin what netui does today, ahead of the refactor in `AUDIT.md`.
//!
//! A test whose name starts with a finding ID (`b1_`, `s1_`, ...) asserts behavior that
//! the audit calls a bug. The commit that fixes the finding must change that test.

mod config;
mod iwd_backend;
mod keys;
mod mock_bus;
mod networkd_backend;
mod render;
mod selection;
mod status;

use std::net::IpAddr;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use tokio::runtime::{Builder, Runtime};

use crate::{
    app::{App, BackendEvent},
    backend::{NetworkInterface, OperationalState, WifiNetwork, WifiSecurity},
    handle_terminal_event,
};

/// An `App` that can be driven by key presses without reaching any system service.
///
/// Key handlers call `tokio::spawn` with tasks that open the real system bus. A
/// current-thread runtime runs tasks only inside `block_on`, which is never called here,
/// so those tasks are queued, counted and dropped without running.
struct Harness {
    app: App,
    runtime: Runtime,
}

impl Harness {
    fn new() -> Self {
        Self {
            app: App::new(),
            runtime: Builder::new_current_thread().build().expect("test runtime"),
        }
    }

    fn with_networks(networks: Vec<WifiNetwork>) -> Self {
        let mut harness = Self::new();
        harness.networks(networks);
        harness
    }

    fn event(&mut self, event: Event) {
        let _guard = self.runtime.enter();
        handle_terminal_event(&mut self.app, event);
    }

    fn press(&mut self, code: KeyCode) {
        self.event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn type_text(&mut self, text: &str) {
        for character in text.chars() {
            self.press(KeyCode::Char(character));
        }
    }

    /// Number of backend tasks the key handlers have spawned so far.
    fn spawned(&self) -> usize {
        self.runtime.metrics().num_alive_tasks()
    }

    fn apply(&mut self, event: BackendEvent) {
        self.app.apply_backend_event(event);
    }

    fn networks(&mut self, networks: Vec<WifiNetwork>) {
        self.apply(BackendEvent::WifiNetworksUpdated(networks));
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

/// An unknown WPA personal network.
fn secured(ssid: &str, signal_strength: u8) -> WifiNetwork {
    WifiNetwork {
        ssid: ssid.into(),
        signal_strength,
        security: WifiSecurity::WpaPersonal,
        secure: true,
        connected: false,
        is_known: false,
    }
}

fn open(ssid: &str, signal_strength: u8) -> WifiNetwork {
    WifiNetwork {
        security: WifiSecurity::Open,
        secure: false,
        ..secured(ssid, signal_strength)
    }
}

fn known(ssid: &str, signal_strength: u8) -> WifiNetwork {
    WifiNetwork {
        is_known: true,
        ..secured(ssid, signal_strength)
    }
}

fn connected(ssid: &str, signal_strength: u8) -> WifiNetwork {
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
        operational_state: OperationalState::Unknown,
        is_loopback: true,
        ..interface("lo", &["127.0.0.1"])
    }
}
