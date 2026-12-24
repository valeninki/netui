//! `NetworkdDbus` against the mock networkd on a private bus.

use tokio::sync::mpsc;

use super::mock_bus::{
    PrivateBus,
    networkd::{Link, MockNetworkd, RunningNetworkd, link},
    wait_for_event,
};
use crate::{
    app::{BACKEND_EVENT_CHANNEL_CAPACITY, BackendEvent},
    backend::{NetworkInterface, NetworkdManager, OperationalState, networkd::NetworkdDbus},
};

/// The bus is returned first so that it is dropped last.
async fn start(links: Vec<Link>) -> (PrivateBus, RunningNetworkd, NetworkdDbus) {
    let bus = PrivateBus::start();
    let networkd = MockNetworkd::start(&bus, links).await;
    let backend = NetworkdDbus::from_connection(bus.connect().await);
    (bus, networkd, backend)
}

fn interface(name: &str, addresses: &[&str]) -> NetworkInterface {
    NetworkInterface {
        name: name.into(),
        operational_state: OperationalState::Routable,
        carrier: true,
        ip_addresses: addresses
            .iter()
            .map(|address| address.parse().expect("test address"))
            .collect(),
        is_wired: false,
        is_wireless: false,
        is_loopback: false,
    }
}

#[tokio::test]
async fn maps_each_link_to_an_interface() {
    let (_bus, _networkd, backend) = start(vec![
        link(1, "lo", "loopback")
            .states("carrier", "carrier")
            .address("127.0.0.1", 8),
        link(2, "eth0", "ether")
            .address("192.0.2.2", 24)
            .address("2001:db8::2", 64),
        link(12, "wlan0", "wlan").states("no-carrier", "no-carrier"),
    ])
    .await;

    assert_eq!(
        backend.get_interfaces().await.unwrap(),
        [
            NetworkInterface {
                operational_state: OperationalState::Unknown,
                is_loopback: true,
                ..interface("lo", &["127.0.0.1"])
            },
            NetworkInterface {
                is_wired: true,
                ..interface("eth0", &["192.0.2.2", "2001:db8::2"])
            },
            NetworkInterface {
                operational_state: OperationalState::NoCarrier,
                carrier: false,
                is_wireless: true,
                ..interface("wlan0", &[])
            },
        ]
    );
}

#[tokio::test]
async fn b7_one_vanished_link_fails_the_whole_list() {
    let (_bus, _networkd, backend) = start(vec![
        link(1, "lo", "loopback"),
        link(2, "eth0", "ether"),
        link(3, "veth1", "ether").kind("veth").vanished(),
    ])
    .await;

    let message = backend.get_interfaces().await.unwrap_err().to_string();

    assert!(
        message.contains("org.freedesktop.resolve1.NoSuchLink"),
        "{message}"
    );
}

#[tokio::test]
async fn b14_a_working_bridge_port_shows_no_carrier_and_virtual_links_look_wired() {
    let (_bus, _networkd, backend) = start(vec![
        link(2, "eth0", "ether").states("enslaved", "enslaved"),
        link(3, "veth1", "ether").kind("veth"),
    ])
    .await;

    let interfaces = backend.get_interfaces().await.unwrap();

    assert_eq!(interfaces[0].operational_state, OperationalState::Unknown);
    assert!(!interfaces[0].carrier);
    assert!(interfaces[1].is_wired);
}

#[tokio::test]
async fn the_listener_follows_link_changes() {
    let (_bus, networkd, backend) = start(vec![link(2, "eth0", "ether")]).await;
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let listener = backend.spawn_listener(sender);
    let interfaces = |event| match event {
        BackendEvent::InterfacesUpdated(interfaces) => Some(interfaces),
        _ => None,
    };

    let first = wait_for_event(&mut events, interfaces, async || {}).await;
    assert!(first[0].carrier);

    // Well inside the 30 second poll, so only the signal can bring this.
    wait_for_event(
        &mut events,
        |event| interfaces(event).filter(|links| !links[0].carrier),
        async || networkd.set_states(2, "no-carrier", "no-carrier").await,
    )
    .await;
    listener.abort();
}
