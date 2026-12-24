//! `IwdBackend` against the mock iwd on a private bus: list, connect, disconnect, forget.
//!
//! The free functions in `backend/mod.rs` that the key handlers call open the system bus
//! themselves, so they are not reachable from here.

use tokio::sync::mpsc;

use super::mock_bus::{
    PrivateBus,
    iwd::{MockIwd, RunningIwd, Station, known_path, network, network_path, station, station_path},
    wait_for_event,
};
use crate::{
    app::{BACKEND_EVENT_CHANNEL_CAPACITY, BackendEvent},
    backend::{BackendError, WifiBackend, WifiNetwork, WifiSecurity, iwd::IwdBackend},
};

/// The bus is returned first so that it is dropped last.
async fn start(
    stations: Vec<Station>,
    out_of_range: Vec<(&'static str, &'static str)>,
) -> (PrivateBus, RunningIwd, IwdBackend) {
    let bus = PrivateBus::start();
    let iwd = MockIwd::start(&bus, stations, out_of_range).await;
    let backend = IwdBackend::from_connection(bus.connect().await);
    (bus, iwd, backend)
}

async fn connect(backend: &IwdBackend, ssid: &str, password: &str) -> Result<(), BackendError> {
    backend
        .initiate_connection(ssid.into(), password.into())
        .await
}

fn error(result: Result<(), BackendError>) -> String {
    result.expect_err("expected a failure").to_string()
}

/// The calls of one connection attempt that needed the passphrase agent.
fn with_agent(call: String) -> [String; 3] {
    ["RegisterAgent".into(), call, "UnregisterAgent".into()]
}

fn row(ssid: &str, signal: u8, security: WifiSecurity) -> WifiNetwork {
    WifiNetwork {
        ssid: ssid.into(),
        signal_strength: signal,
        security,
        secure: security.is_secure(),
        connected: false,
        is_known: false,
    }
}

#[tokio::test]
async fn lists_each_network_with_its_signal_security_and_flags() {
    let (_bus, _iwd, backend) = start(
        vec![station(
            3,
            vec![
                network("home", "psk", -4000).connected(),
                network("cafe", "open", -6400),
                network("campus", "8021x", -7600),
                network("old", "wep", -10_000).known(),
            ],
        )],
        vec![("away", "psk")],
    )
    .await;

    // Sorted by name; `App` sorts again for the screen. Saved networks out of range are
    // not listed.
    assert_eq!(
        backend.get_networks().await.unwrap(),
        [
            row("cafe", 60, WifiSecurity::Open),
            row("campus", 40, WifiSecurity::WpaEnterprise),
            WifiNetwork {
                connected: true,
                is_known: true,
                ..row("home", 100, WifiSecurity::WpaPersonal)
            },
            WifiNetwork {
                is_known: true,
                ..row("old", 0, WifiSecurity::Wep)
            },
        ]
    );
}

#[tokio::test]
async fn lists_the_networks_of_every_station() {
    let (_bus, _iwd, backend) = start(
        vec![
            station(3, vec![network("home", "psk", -7000)]),
            station(
                4,
                vec![
                    network("home", "psk", -4000),
                    network("other", "psk", -7000),
                ],
            ),
        ],
        Vec::new(),
    )
    .await;

    assert_eq!(
        backend.get_networks().await.unwrap(),
        [
            row("home", 100, WifiSecurity::WpaPersonal),
            row("other", 50, WifiSecurity::WpaPersonal),
        ]
    );
}

#[tokio::test]
async fn connects_to_a_saved_network_without_asking_for_a_passphrase() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).known()])],
        Vec::new(),
    )
    .await;

    connect(&backend, "home", "").await.unwrap();

    assert_eq!(
        iwd.calls(),
        with_agent(format!("Connect {}", network_path(3, "home", "psk")))
    );
    assert!(iwd.passphrases().is_empty());
    assert_eq!(iwd.station_state(3), "connected");
}

#[tokio::test]
async fn hands_the_typed_passphrase_to_iwd_through_the_agent() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000)])],
        Vec::new(),
    )
    .await;

    connect(&backend, "home", "correct horse").await.unwrap();

    let path = network_path(3, "home", "psk");
    assert_eq!(
        iwd.passphrases(),
        [(path.clone(), "correct horse".to_owned())]
    );
    assert_eq!(iwd.calls(), with_agent(format!("Connect {path}")));
    assert_eq!(iwd.registered_agents(), 0);
    assert!(iwd.is_saved("home", "psk"));
}

#[tokio::test]
async fn a_wrong_passphrase_fails_and_the_agent_is_removed() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000)])],
        Vec::new(),
    )
    .await;

    let message = error(connect(&backend, "home", "wrong horse").await);

    assert!(message.contains("net.connman.iwd.Failed"), "{message}");
    assert_eq!(iwd.registered_agents(), 0);
    assert!(!iwd.is_saved("home", "psk"));
    // The agent was removed, so a second attempt can register it again.
    connect(&backend, "home", "correct horse").await.unwrap();
}

#[tokio::test]
async fn b10_a_changed_passphrase_cannot_be_supplied() {
    let (_bus, iwd, backend) = start(
        vec![station(
            3,
            vec![network("home", "psk", -4000).saved_with("previous horse")],
        )],
        Vec::new(),
    )
    .await;

    // netui passes no passphrase for a saved network.
    let first = error(connect(&backend, "home", "").await);
    assert!(first.contains("net.connman.iwd.Failed"), "{first}");

    // iwd now asks the agent, which answers with that empty string.
    let second = error(connect(&backend, "home", "").await);
    assert!(second.contains("net.connman.iwd.InvalidFormat"), "{second}");
    assert_eq!(
        iwd.passphrases(),
        [(network_path(3, "home", "psk"), String::new())]
    );
}

#[tokio::test]
async fn connects_to_an_open_network() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("cafe", "open", -4000)])],
        Vec::new(),
    )
    .await;

    connect(&backend, "cafe", "").await.unwrap();

    assert!(iwd.passphrases().is_empty());
    assert_eq!(iwd.station_state(3), "connected");
}

#[tokio::test]
async fn a_network_that_is_no_longer_visible_cannot_be_joined() {
    let (_bus, iwd, backend) = start(vec![station(3, Vec::new())], Vec::new()).await;

    let message = error(connect(&backend, "home", "").await);

    assert!(message.contains("no longer available"), "{message}");
    assert!(iwd.calls().is_empty());
}

#[tokio::test]
async fn b11_a_provisioned_enterprise_network_is_refused_without_calling_iwd() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("eduroam", "8021x", -4000).known()])],
        Vec::new(),
    )
    .await;

    let message = error(connect(&backend, "eduroam", "").await);

    assert!(message.contains("enterprise"), "{message}");
    assert!(iwd.calls().is_empty());
}

#[tokio::test]
async fn s1_connecting_to_a_secured_row_can_join_the_open_network() {
    let (_bus, iwd, backend) = start(
        vec![station(
            3,
            vec![
                network("Cafe", "psk", -6000),
                network("Cafe", "open", -4000),
            ],
        )],
        Vec::new(),
    )
    .await;
    let rows = backend.get_networks().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].security, WifiSecurity::WpaPersonal);

    connect(&backend, "Cafe", "correct horse").await.unwrap();

    assert_eq!(
        iwd.calls(),
        with_agent(format!("Connect {}", network_path(3, "Cafe", "open")))
    );
    assert!(iwd.passphrases().is_empty());
}

#[tokio::test]
async fn disconnects_the_connected_station() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).connected()])],
        Vec::new(),
    )
    .await;

    backend.disconnect_current_network().await.unwrap();

    assert_eq!(iwd.calls(), [format!("Disconnect {}", station_path(3))]);
    assert_eq!(iwd.station_state(3), "disconnected");
}

#[tokio::test]
async fn disconnecting_when_nothing_is_connected_is_an_error() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000)])],
        Vec::new(),
    )
    .await;

    let message = error(backend.disconnect_current_network().await);

    assert!(message.contains("no connected Wi-Fi network"), "{message}");
    assert!(iwd.calls().is_empty());
}

#[tokio::test]
async fn b12_disconnect_takes_the_first_connected_station_whatever_was_chosen() {
    let (_bus, iwd, backend) = start(
        vec![
            station(3, vec![network("first", "psk", -4000).connected()]),
            station(4, vec![network("second", "psk", -4000).connected()]),
        ],
        Vec::new(),
    )
    .await;

    // The trait has no way to say which one.
    backend.disconnect_current_network().await.unwrap();

    assert_eq!(iwd.calls(), [format!("Disconnect {}", station_path(3))]);
    assert_eq!(iwd.station_state(4), "connected");
}

#[tokio::test]
async fn b12_a_roaming_station_cannot_be_disconnected() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).connected()]).state("roaming")],
        Vec::new(),
    )
    .await;

    assert!(backend.disconnect_current_network().await.is_err());
    assert!(iwd.calls().is_empty());
}

#[tokio::test]
async fn forgets_the_saved_profile_of_a_visible_network() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).known()])],
        Vec::new(),
    )
    .await;

    backend.forget_network("home".into()).await.unwrap();

    assert_eq!(
        iwd.calls(),
        [format!("Forget {}", known_path("home", "psk"))]
    );
    assert!(!iwd.is_saved("home", "psk"));
}

#[tokio::test]
async fn forgets_a_saved_network_that_is_out_of_range() {
    let (_bus, iwd, backend) = start(vec![station(3, Vec::new())], vec![("away", "psk")]).await;

    backend.forget_network("away".into()).await.unwrap();

    assert_eq!(
        iwd.calls(),
        [format!("Forget {}", known_path("away", "psk"))]
    );
}

#[tokio::test]
async fn forgetting_the_connected_network_takes_the_station_offline() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).connected()])],
        Vec::new(),
    )
    .await;

    backend.forget_network("home".into()).await.unwrap();

    // The mock removes the profile after it replies, as iwd does.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while iwd.station_state(3) != "disconnected" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("station stayed connected");
}

// iwd has no `KnownNetwork` property on an unsaved network, so netui reports the failed
// property read instead of "no saved profile".
#[tokio::test]
async fn b17_forgetting_an_unsaved_network_reports_a_property_error() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("cafe", "open", -4000)])],
        Vec::new(),
    )
    .await;

    let message = error(backend.forget_network("cafe".into()).await);

    assert!(
        message.contains("org.freedesktop.DBus.Error.Failed"),
        "{message}"
    );
    assert!(iwd.calls().is_empty());
}

// The same property read ends the search, so a saved profile out of range is not reached
// when an unsaved network with that name is visible.
#[tokio::test]
async fn b18_an_unsaved_twin_prevents_forgetting_a_saved_network() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("Cafe", "open", -4000)])],
        vec![("Cafe", "psk")],
    )
    .await;

    assert!(backend.forget_network("Cafe".into()).await.is_err());

    assert!(iwd.is_saved("Cafe", "psk"));
}

/// Names are sanitized only when drawn, so iwd must see them exactly as it sent them.
#[tokio::test]
async fn a_name_with_control_characters_is_used_unchanged() {
    const RAW: &str = "a\u{1b}]0;x\u{7}\n\u{202e}b";
    // Both are drawn as "a�]0;x���b".
    const TWIN: &str = "a\u{1b}]0;x\u{7}\r\u{202e}b";
    let (_bus, iwd, backend) = start(
        vec![station(
            3,
            vec![
                network(TWIN, "psk", -4000).known(),
                network(RAW, "psk", -6000),
            ],
        )],
        Vec::new(),
    )
    .await;

    let listed = backend.get_networks().await.unwrap();
    let names: Vec<_> = listed.iter().map(|network| network.ssid.as_str()).collect();
    assert_eq!(names, [RAW, TWIN]);

    connect(&backend, RAW, "correct horse").await.unwrap();
    backend.forget_network(RAW.into()).await.unwrap();

    let [register, connect, unregister] =
        with_agent(format!("Connect {}", network_path(3, RAW, "psk")));
    let forget = format!("Forget {}", known_path(RAW, "psk"));
    assert_eq!(iwd.calls(), [register, connect, unregister, forget]);
    assert!(iwd.is_saved(TWIN, "psk"));
}

#[tokio::test]
async fn the_listener_scans_lists_and_follows_station_changes() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).known()])],
        Vec::new(),
    )
    .await;
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let listener = backend.spawn_listener(sender);
    let networks = |event| match event {
        BackendEvent::WifiNetworksUpdated(networks) => Some(networks),
        _ => None,
    };

    let listed = wait_for_event(&mut events, networks, async || {}).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(iwd.calls(), [format!("Scan {}", station_path(3))]);

    // Well inside the 30 second poll, so only the signal can bring this.
    wait_for_event(&mut events, networks, async || {
        iwd.set_station_state(3, "disconnected").await;
    })
    .await;
    listener.abort();
}

#[tokio::test]
async fn the_listener_reports_wifi_off_when_there_is_no_station() {
    let (_bus, _iwd, backend) = start(Vec::new(), Vec::new()).await;
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let listener = backend.spawn_listener(sender);

    wait_for_event(
        &mut events,
        |event| matches!(event, BackendEvent::WifiTurnedOff).then_some(()),
        async || {},
    )
    .await;
    listener.abort();
}
