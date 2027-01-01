//! Another user of the bus sends netui a message with something in its header that zbus does not
//! know (`AUDIT.md`, S9).

use std::time::Duration;

use zbus::{Connection, fdo::DBusProxy};

use super::mock_bus::{
    PrivateBus,
    attacker::{Attacker, Unknown},
    iwd::{MockIwd, network, network_path, station},
    networkd::{MockNetworkd, link},
};
use crate::{
    Netui,
    app::App,
    backend::{
        bus::{Cancel, Timeouts},
        detect_wifi_backend, initiate_connection,
    },
    model::OperationalState,
};

/// Longer than anything here should take, so that a test fails instead of hanging.
const PATIENCE: Duration = Duration::from_secs(10);

const BOTH: [Unknown; 2] = [Unknown::Field, Unknown::Flag];

/// Tells the connections of netui from those of the mocks, which use zbus as well.
struct Others {
    observer: Connection,
    names: Vec<String>,
}

impl Others {
    /// Everyone who is on the bus now. netui must not be there yet.
    async fn on(bus: &PrivateBus) -> Self {
        let mut others = Self {
            observer: bus.connect().await,
            names: Vec::new(),
        };
        others.names = others.connections_of_netui().await;
        others
    }

    async fn connections_of_netui(&self) -> Vec<String> {
        let bus = DBusProxy::new(&self.observer).await.expect("bus");
        let names = bus.list_names().await.expect("names");
        let names = names.iter().map(|name| name.to_string());
        names
            .filter(|name| name.starts_with(':') && !self.names.contains(name))
            .collect()
    }

    /// Sends a message to every connection that netui has open, at least `expected` of them.
    async fn attack_netui(&self, bus: &PrivateBus, unknown: Unknown, expected: usize) {
        let targets = self.connections_of_netui().await;
        assert!(targets.len() >= expected, "{targets:?}");
        let mut attacker = Attacker::connect(bus);
        for target in &targets {
            attacker.send(unknown, target);
        }
    }
}

/// Applies what the backends report until `done`, running `poke` while nothing arrives.
async fn listen_until(netui: &mut Netui, done: impl Fn(&App) -> bool, mut poke: impl AsyncFnMut()) {
    let listening = async {
        while !done(&netui.app) {
            match tokio::time::timeout(Duration::from_millis(100), netui.recv_backend_event()).await
            {
                Ok(event) => netui.apply_backend_event(event.expect("event")),
                Err(_) => poke().await,
            }
        }
    };
    tokio::time::timeout(PATIENCE, listening)
        .await
        .expect("netui does not notice the change");
}

#[tokio::test]
async fn a_message_with_an_unknown_header_does_not_stop_the_lists() {
    for unknown in BOTH {
        let private = PrivateBus::start_broker().await;
        let networks = vec![network("home", "psk", -4000), network("work", "psk", -5000)];
        let iwd = MockIwd::start(&private, vec![station(3, networks)], Vec::new()).await;
        let networkd = MockNetworkd::start(&private, vec![link(2, "eth0", "ether")]).await;
        let others = Others::on(&private).await;

        let mut netui = Netui::new(private.bus(Timeouts::default()));
        netui.start_backends();
        let is_complete = |app: &App| app.wifi_networks().len() == 2 && app.interfaces().len() == 1;
        listen_until(&mut netui, is_complete, async || {}).await;
        others.attack_netui(&private, unknown, 2).await;

        iwd.lose(&network_path(3, "work", "psk"));
        let is_updated = |app: &App| {
            app.wifi_networks().len() == 1
                && app.interfaces()[0].operational_state == OperationalState::NoCarrier
        };
        let change = async || {
            networkd.set_states(2, "no-carrier", "no-carrier").await;
            iwd.set_station_state(3, "disconnected").await;
        };
        listen_until(&mut netui, is_updated, change).await;
        assert!(
            !netui.app.status_is_error(),
            "{}",
            netui.app.status_message()
        );
    }
}

/// iwd calls netui back for the passphrase, on the connection that was attacked.
#[tokio::test]
async fn a_message_with_an_unknown_header_does_not_stop_a_connection_attempt() {
    for unknown in BOTH {
        let private = PrivateBus::start_broker().await;
        let networks = vec![network("home", "psk", -4000)];
        let iwd = MockIwd::start(&private, vec![station(3, networks)], Vec::new()).await;
        let bus = private.bus(Timeouts::default());
        let home = {
            let backend = detect_wifi_backend(&bus, bus.timeouts.call).await.unwrap();
            let rows = backend.expect("iwd").get_networks().await.unwrap();
            rows.into_iter().next().expect("a network")
        };
        let others = Others::on(&private).await;
        iwd.delay("RegisterAgent", Duration::from_millis(500));

        let mut cancel = Cancel::never();
        let connect = initiate_connection(&bus, &home, "correct horse".into(), &mut cancel);
        let (result, ()) = tokio::join!(connect, async {
            iwd.received("RegisterAgent").await;
            others.attack_netui(&private, unknown, 1).await;
        });

        result.unwrap();
        assert_eq!(iwd.station_state(3), "connected", "{unknown:?}");
        assert_eq!(iwd.passphrases().len(), 1, "{unknown:?}");
    }
}
