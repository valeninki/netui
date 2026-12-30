//! The networkd backend against the mock networkd on a private bus.

use std::time::{Duration, Instant};

use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    interface,
    mock_bus::{
        PrivateBus, SilentBus,
        networkd::{Link, MockNetworkd, RunningNetworkd, link},
        wait_for_event,
    },
};
use crate::{
    app::BACKEND_EVENT_CHANNEL_CAPACITY,
    backend::{
        NetworkdManager,
        bus::{Bus, Timeouts},
        networkd::{NetworkdDbus, spawn_listener},
    },
    event::{BackendEvent, Source},
    model::{NetworkInterface, OperationalState},
};

/// The bus is returned first so that it is dropped last.
async fn start(links: Vec<Link>) -> (PrivateBus, RunningNetworkd, NetworkdDbus) {
    let bus = PrivateBus::start();
    let networkd = MockNetworkd::start(&bus, links).await;
    let backend = NetworkdDbus::new(bus.connect().await, networkd.owner());
    (bus, networkd, backend)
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
                operational_state: OperationalState::Carrier,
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
async fn b7_a_vanished_link_is_left_out() {
    let (_bus, networkd, backend) = start(vec![
        link(1, "lo", "loopback"),
        link(3, "veth1", "ether").kind("veth").vanished(),
        link(2, "eth0", "ether"),
    ])
    .await;

    let interfaces = backend.get_interfaces().await.unwrap();
    let names: Vec<_> = interfaces.iter().map(|link| &*link.name).collect();
    assert_eq!(names, ["lo", "eth0"]);

    // Any other error can hide a link that exists.
    networkd.fail_descriptions(Some("org.freedesktop.DBus.Error.AccessDenied"));
    let error = backend.get_interfaces().await.unwrap_err().to_string();
    assert!(error.contains("AccessDenied"), "{error}");
}

#[tokio::test]
async fn b14_every_state_of_networkd_is_known() {
    use OperationalState as State;

    // The state, whether its carrier counts as one, and the carrier states that go with it.
    let cases = [
        ("missing", State::Missing, "off", false),
        ("off", State::Off, "off", false),
        ("no-carrier", State::NoCarrier, "no-carrier", false),
        ("dormant", State::Dormant, "dormant", false),
        (
            "degraded-carrier",
            State::DegradedCarrier,
            "degraded-carrier",
            true,
        ),
        ("carrier", State::Carrier, "carrier", true),
        ("degraded", State::Degraded, "carrier", true),
        ("enslaved", State::Enslaved, "enslaved", true),
        ("routable", State::Routable, "carrier", true),
        ("new-in-262", State::Unknown, "new-in-262", false),
    ];
    let links = (1..)
        .zip(cases)
        .map(|(index, (operational, _, carrier, _))| {
            link(index, "eth0", "ether").states(operational, carrier)
        });
    let (_bus, _networkd, backend) = start(links.collect()).await;

    let interfaces = backend.get_interfaces().await.unwrap();

    assert_eq!(interfaces.len(), cases.len());
    for (interface, (name, state, _, carrier)) in interfaces.iter().zip(cases) {
        assert_eq!(interface.operational_state, state, "{name}");
        assert_eq!(interface.carrier, carrier, "{name}");
    }
}

#[tokio::test]
async fn b14_only_links_without_a_kind_are_ethernet_ports() {
    let (_bus, _networkd, backend) = start(vec![
        link(2, "eth0", "ether").states("enslaved", "enslaved"),
        link(3, "veth1", "ether").kind("veth"),
        link(4, "tap0", "ether").kind("tun"),
        link(5, "br0", "bridge").kind("bridge"),
    ])
    .await;

    let interfaces = backend.get_interfaces().await.unwrap();

    let wired: Vec<_> = interfaces.iter().map(|link| link.is_wired).collect();
    assert_eq!(wired, [true, false, false, false]);
}

// The listener

/// Well inside the 30 second poll, so only a signal can bring a change in this time.
const AT_ONCE: Duration = Duration::from_secs(1);

const NOT_RUNNING: &str = "systemd-networkd is not running";

/// A listener whose events are read as short texts.
struct Listener {
    events: mpsc::Receiver<BackendEvent>,
    task: JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Listener {
    async fn start(bus: &PrivateBus) -> Self {
        Self::on(bus.bus(Timeouts::default()))
    }

    fn on(bus: Bus) -> Self {
        let (sender, events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
        let task = spawn_listener(bus, sender);
        Self { events, task }
    }

    async fn next(&mut self) -> String {
        wait_for_event(&mut self.events, |event| Some(text(event)), async || {}).await
    }

    /// Everything that is reported during `time`.
    async fn during(&mut self, time: Duration) -> Vec<String> {
        let mut seen = Vec::new();
        let listening = async {
            while let Some(event) = self.events.recv().await {
                seen.push(text(event));
            }
        };
        let _ = tokio::time::timeout(time, listening).await;
        seen
    }
}

/// The links with a carrier have a plus.
fn text(event: BackendEvent) -> String {
    match event {
        BackendEvent::InterfacesUpdated(interfaces) => {
            let links = interfaces.iter().map(|link| {
                let carrier = if link.carrier { "+" } else { "-" };
                format!("{}{carrier}", link.name)
            });
            links.collect::<Vec<_>>().join(" ")
        }
        BackendEvent::Failed {
            source: Source::Networkd,
            error,
        } => error,
        event => format!("{event:?}"),
    }
}

#[tokio::test]
async fn b8_links_that_change_come_or_go_are_noticed_at_once() {
    let bus = PrivateBus::start();
    let networkd = MockNetworkd::start(&bus, vec![link(2, "eth0", "ether")]).await;
    let mut listener = Listener::start(&bus).await;
    assert_eq!(listener.next().await, "eth0+");

    let started = Instant::now();
    networkd.set_states(2, "no-carrier", "no-carrier").await;
    assert_eq!(listener.next().await, "eth0-");
    networkd.plug_in(link(13, "usb0", "ether")).await;
    assert_eq!(listener.next().await, "eth0- usb0+");
    // Also one that was not there when netui began to listen.
    networkd.set_states(13, "off", "off").await;
    assert_eq!(listener.next().await, "eth0- usb0-");
    networkd.unplug(13).await;
    assert_eq!(listener.next().await, "eth0-");
    networkd.unplug(2).await;
    assert_eq!(listener.next().await, "");
    networkd.plug_in(link(2, "eth0", "ether")).await;
    assert_eq!(listener.next().await, "eth0+");
    assert!(started.elapsed() < AT_ONCE);
}

/// More signals than zbus keeps for one rule (64), while netui waits for an answer on the same
/// connection. They must neither hold up that answer nor get lost.
#[tokio::test]
async fn b8_changes_while_the_links_are_read_lead_to_one_more_round() {
    let bus = PrivateBus::start();
    let networkd = MockNetworkd::start(&bus, vec![link(2, "eth0", "ether")]).await;
    networkd.delay_descriptions(Duration::from_millis(500));
    let mut listener = Listener::start(&bus).await;

    // The answer that is on its way does not have these.
    tokio::time::sleep(Duration::from_millis(200)).await;
    networkd.set_states(2, "no-carrier", "no-carrier").await;
    for _ in 0..200 {
        networkd.set_states(2, "off", "off").await;
    }

    let seen = listener.during(Duration::from_secs(3)).await;
    assert_eq!(seen, ["eth0+", "eth0-"]);
}

#[tokio::test]
async fn b7_an_error_is_followed_by_another_try_soon() {
    let bus = PrivateBus::start();
    let networkd = MockNetworkd::start(&bus, vec![link(2, "eth0", "ether")]).await;
    networkd.fail_descriptions(Some("org.freedesktop.DBus.Error.Failed"));
    let mut listener = Listener::start(&bus).await;
    let error = "backend operation failed: org.freedesktop.DBus.Error.Failed: mock failure";
    assert_eq!(listener.next().await, error);

    // No signal says that it works again.
    networkd.fail_descriptions(None);
    assert_eq!(listener.next().await, "eth0+");
}

#[tokio::test]
async fn a_lost_bus_is_reported_and_the_next_one_used() {
    let silent = SilentBus::start();
    let first = PrivateBus::start();
    silent.becomes(&first);
    let _networkd = MockNetworkd::start(&first, vec![link(2, "eth0", "ether")]).await;
    let mut listener = Listener::on(silent.bus(Timeouts::default()));
    assert_eq!(listener.next().await, "eth0+");

    let second = PrivateBus::start();
    let _networkd = MockNetworkd::start(&second, vec![link(3, "eth1", "ether")]).await;
    silent.becomes(&second);
    drop(first);
    let lost = "backend operation failed: the connection to the system bus was lost";
    assert_eq!(listener.next().await, lost);
    assert_eq!(listener.next().await, "eth1+");
}

#[tokio::test]
async fn b9_a_stopped_networkd_is_not_started_again_and_used_when_it_is_back() {
    let bus = PrivateBus::start_with_activation("org.freedesktop.network1");
    let networkd = MockNetworkd::start(&bus, vec![link(2, "eth0", "ether")]).await;
    let owner = networkd.owner();
    let mut listener = Listener::start(&bus).await;
    assert_eq!(listener.next().await, "eth0+");

    networkd.stop().await;
    assert_eq!(listener.next().await, NOT_RUNNING);
    // It can go between finding it and calling it.
    let backend = NetworkdDbus::new(bus.connect().await, owner);
    assert!(backend.get_interfaces().await.is_err());
    // Longer than the interval at which netui used to call it.
    assert!(listener.during(Duration::from_secs(5)).await.is_empty());
    // And without one from the start.
    let mut late = Listener::start(&bus).await;
    assert_eq!(late.next().await, NOT_RUNNING);
    assert_eq!(bus.activations(), "");

    let started = Instant::now();
    let networkd = MockNetworkd::start(&bus, vec![link(3, "eth1", "ether")]).await;
    for listener in [&mut listener, &mut late] {
        assert_eq!(listener.next().await, "eth1+");
    }
    networkd.set_states(3, "off", "off").await;
    assert_eq!(listener.next().await, "eth1-");
    assert!(started.elapsed() < AT_ONCE);

    // The bus does start it for a call to its name, or this test would prove nothing.
    networkd.stop().await;
    assert_eq!(listener.next().await, NOT_RUNNING);
    let name = Some("org.freedesktop.network1");
    let peer = Some("org.freedesktop.DBus.Peer");
    let call = bus.connect().await;
    let called = call.call_method(name, "/", peer, "Ping", &());
    assert!(called.await.is_err());
    assert_eq!(bus.activations(), "org.freedesktop.network1\n");
}

/// It stops while netui waits for an answer. That is one error, not two.
#[tokio::test]
async fn b9_networkd_can_stop_while_it_is_read() {
    let bus = PrivateBus::start();
    let networkd = MockNetworkd::start(&bus, vec![link(2, "eth0", "ether")]).await;
    networkd.delay_descriptions(Duration::from_secs(5));
    let mut listener = Listener::start(&bus).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    networkd.stop().await;

    assert_eq!(listener.during(Duration::from_secs(3)).await, [NOT_RUNNING]);
}
