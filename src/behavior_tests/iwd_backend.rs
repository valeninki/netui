//! `IwdBackend` against the mock iwd on a private bus: list, connect, disconnect, forget.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use netui_helper::bus_error;
use tokio::sync::{mpsc, watch};
use zbus::{
    OwnedObjectPath,
    fdo::{IntrospectableProxy, ObjectManagerProxy, PropertiesProxy},
};

use super::list_networks;
use super::mock_bus::{
    PrivateBus,
    iwd::{
        MockIwd, Radio, RunningIwd, Station, known_path, network, network_path, station,
        station_path,
    },
    wait_for_event,
};
use crate::{
    app::{App, BACKEND_EVENT_CHANNEL_CAPACITY, InputMode, SelectedNetworkAction},
    backend::{
        BackendError, WifiBackend,
        bus::{Bus, Cancel, Timeouts},
        iwd::IwdBackend,
        spawn_wifi_listener,
    },
    event::BackendEvent,
    model::{NetworkObjects, WifiNetwork, WifiSecurity, WifiService},
};

/// The bus is returned first so that it is dropped last.
async fn start(
    stations: Vec<Station>,
    out_of_range: Vec<(&'static str, &'static str)>,
) -> (PrivateBus, RunningIwd, IwdBackend) {
    let bus = PrivateBus::start();
    let iwd = MockIwd::start(&bus, stations, out_of_range).await;
    let backend = IwdBackend::new(bus.connect().await, iwd.owner(), Timeouts::default());
    (bus, iwd, backend)
}

/// The one row with this name.
async fn listed(backend: &IwdBackend, ssid: &str) -> WifiNetwork {
    let mut rows = backend.get_networks().await.unwrap();
    rows.retain(|row| row.ssid == ssid);
    let [row]: [WifiNetwork; 1] = rows.try_into().expect("one row with that name");
    row
}

/// The rows of an open and a secured network that share a name, in that order.
async fn twins(backend: &IwdBackend) -> [WifiNetwork; 2] {
    let rows = backend.get_networks().await.unwrap();
    let rows: [WifiNetwork; 2] = rows.try_into().expect("two rows");
    assert_eq!(rows[0].ssid, rows[1].ssid);
    assert_eq!(rows[0].security, WifiSecurity::Open);
    assert_eq!(rows[1].security, WifiSecurity::WpaPersonal);
    rows
}

async fn connect(backend: &IwdBackend, ssid: &str, password: &str) -> Result<(), BackendError> {
    let row = listed(backend, ssid).await;
    let mut cancel = Cancel::never();
    backend
        .initiate_connection(&row, password.into(), &mut cancel)
        .await
}

fn error(result: Result<(), BackendError>) -> String {
    result.expect_err("expected a failure").to_string()
}

/// The calls of one connection attempt that needed the passphrase agent.
fn with_agent(call: String) -> [String; 3] {
    ["RegisterAgent".into(), call, "UnregisterAgent".into()]
}

/// The row of an unsaved network, with the objects iwd has for it.
fn row(station: u32, ssid: &str, signal: u8, security: WifiSecurity) -> WifiNetwork {
    let kind = match security {
        WifiSecurity::Open => "open",
        WifiSecurity::Wep => "wep",
        WifiSecurity::WpaPersonal => "psk",
        WifiSecurity::WpaEnterprise => "8021x",
        WifiSecurity::Unknown => panic!("iwd has no such type"),
    };
    let path = |path: String| path.try_into().expect("object path");

    WifiNetwork {
        ssid: ssid.into(),
        ssid_bytes: ssid.into(),
        signal_strength: signal,
        security,
        connected: false,
        objects: NetworkObjects {
            service: WifiService::Iwd,
            adapter: path(station_path(station)),
            interface: format!("wlan{station}"),
            network: path(network_path(station, ssid, kind)),
            profile: None,
        },
    }
}

fn saved(mut row: WifiNetwork, kind: &str) -> WifiNetwork {
    let profile = known_path(&row.ssid, kind);
    row.objects.profile = Some(profile.try_into().expect("object path"));
    row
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
            row(3, "cafe", 60, WifiSecurity::Open),
            row(3, "campus", 40, WifiSecurity::WpaEnterprise),
            WifiNetwork {
                connected: true,
                ..saved(row(3, "home", 100, WifiSecurity::WpaPersonal), "psk")
            },
            saved(row(3, "old", 0, WifiSecurity::Wep), "wep"),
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
            row(4, "home", 100, WifiSecurity::WpaPersonal),
            row(4, "other", 50, WifiSecurity::WpaPersonal),
        ]
    );
}

/// Of two rows that are as good as each other, the adapter first by path stays, in every
/// refresh.
#[tokio::test]
async fn of_two_equal_rows_the_same_adapter_wins_each_time() {
    let home = || vec![network("home", "psk", -5000)];
    let stations = vec![station(4, home()), station(3, home())];
    let (_bus, _iwd, backend) = start(stations, Vec::new()).await;

    for _ in 0..8 {
        let rows = backend.get_networks().await.unwrap();
        assert_eq!(rows, [row(3, "home", 83, WifiSecurity::WpaPersonal)]);
    }
}

#[tokio::test]
async fn an_adapter_that_refuses_its_list_is_an_error() {
    let stations = vec![station(3, vec![network("home", "psk", -5000)])];
    let (_bus, iwd, backend) = start(stations, Vec::new()).await;
    iwd.fail("GetOrderedNetworks", "Permission denied");

    let error = backend.get_networks().await.unwrap_err().to_string();
    let refused = "backend operation failed: net.connman.iwd.Failed: Permission denied";
    assert_eq!(error, refused);
}

#[tokio::test]
async fn an_adapter_that_goes_while_the_list_is_read_is_left_out() {
    let stations = vec![
        station(3, vec![network("home", "psk", -5000)]),
        station(4, vec![network("cafe", "open", -5000)]),
    ];
    let (_bus, iwd, backend) = start(stations, Vec::new()).await;
    // iwd lists both adapters, and answers after one of them has gone.
    iwd.delay("GetManagedObjects", Duration::from_millis(300));

    let unplug = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        iwd.unplug(3).await;
    };
    let (rows, ()) = tokio::join!(backend.get_networks(), unplug);
    assert_eq!(rows.unwrap(), [row(4, "cafe", 83, WifiSecurity::Open)]);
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

/// iwd asks the first registered agent if the program that connects has none.
#[tokio::test]
async fn another_program_that_connects_elsewhere_does_not_get_the_passphrase() {
    let (bus, iwd, backend) = start(
        vec![
            station(3, vec![network("home", "psk", -4000)]),
            station(4, vec![network("other", "psk", -4000)]),
        ],
        Vec::new(),
    )
    .await;
    let program = bus.connect().await;
    let other = network_path(4, "other", "psk");
    // Time for the other program, while netui has an agent but has not called `Connect` yet.
    iwd.delay("RegisterAgent", Duration::from_millis(500));

    let (connected, refused) = tokio::join!(connect(&backend, "home", "correct horse"), async {
        iwd.received("RegisterAgent").await;
        let interface = Some("net.connman.iwd.Network");
        program
            .call_method(Some("net.connman.iwd"), &*other, interface, "Connect", &())
            .await
            .expect_err("there is no passphrase for it")
    });

    assert!(
        bus_error::is(&refused, "net.connman.iwd.Aborted"),
        "{refused}"
    );
    // The other request has not used up the answer.
    connected.unwrap();
    let home = network_path(3, "home", "psk");
    assert_eq!(iwd.passphrases(), [(home, "correct horse".to_owned())]);
    assert_eq!(iwd.station_state(4), "disconnected");
}

#[tokio::test]
async fn the_agent_answers_once_and_only_for_the_network_being_joined() {
    const CANCELED: &str = "net.connman.iwd.Agent.Error.Canceled";
    let networks = vec![
        network("home", "psk", -4000),
        network("home", "open", -4000),
        network("other", "psk", -4000),
    ];
    let (_bus, iwd, backend) = start(vec![station(3, networks)], Vec::new()).await;
    let rows = backend.get_networks().await.unwrap();
    let home = network_path(3, "home", "psk");
    let row = rows
        .iter()
        .find(|row| row.objects.network.as_str() == home)
        .expect("home");
    // It is still joining when the test ends.
    iwd.set_radio(Radio {
        joining: Duration::from_secs(60),
        ..Radio::default()
    });

    let mut cancel = Cancel::never();
    let ask = async {
        while iwd.passphrases().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for path in [
            home.clone(),
            network_path(3, "home", "open"),
            network_path(3, "other", "psk"),
        ] {
            assert_eq!(iwd.ask_agent(&path).await, Err(CANCELED.into()), "{path}");
        }
    };
    tokio::select! {
        result = backend.initiate_connection(row, "correct horse".into(), &mut cancel) => {
            panic!("ended early: {result:?}")
        }
        () = ask => {}
    }

    assert_eq!(iwd.passphrases(), [(home, "correct horse".to_owned())]);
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
async fn a_network_that_has_gone_is_not_replaced_by_one_with_the_same_name() {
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
    let [_, secured] = twins(&backend).await;
    iwd.lose(&network_path(3, "Cafe", "psk"));

    let mut cancel = Cancel::never();
    let result = backend.initiate_connection(&secured, "correct horse".into(), &mut cancel);

    let message = error(result.await);
    assert!(message.contains("no longer available"), "{message}");
    assert!(iwd.calls().is_empty());
}

#[tokio::test]
async fn b11_a_provisioned_enterprise_network_is_joined_without_a_passphrase() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("campus", "8021x", -4000).known()])],
        Vec::new(),
    )
    .await;

    connect(&backend, "campus", "").await.unwrap();

    let path = network_path(3, "campus", "8021x");
    assert_eq!(iwd.calls(), with_agent(format!("Connect {path}")));
    assert!(iwd.passphrases().is_empty());
    assert_eq!(iwd.station_state(3), "connected");
}

/// netui cannot answer iwd's questions about 802.1X. It must say so at once, or iwd would wait.
#[tokio::test]
async fn an_enterprise_profile_without_its_password_fails_at_once() {
    let campus = network("campus", "8021x", -4000).saved_with("");
    let (_bus, iwd, backend) = start(vec![station(3, vec![campus])], Vec::new()).await;

    let connecting = connect(&backend, "campus", "");
    let result = tokio::time::timeout(Duration::from_secs(5), connecting).await;

    let message = error(result.expect("an answer to iwd"));
    assert!(message.contains("net.connman.iwd.Aborted"), "{message}");
    assert_eq!(iwd.station_state(3), "disconnected");
    assert_eq!(iwd.registered_agents(), 0);
}

#[tokio::test]
async fn connects_to_the_chosen_one_of_two_networks_with_the_same_name() {
    for (chosen, kind) in [(0, "open"), (1, "psk")] {
        let (_bus, iwd, backend) = start(
            vec![station(
                3,
                vec![
                    network("Cafe", "psk", -6000),
                    // A stronger signal, so iwd lists it first.
                    network("Cafe", "open", -4000),
                ],
            )],
            Vec::new(),
        )
        .await;
        let rows = twins(&backend).await;

        backend
            .initiate_connection(&rows[chosen], "correct horse".into(), &mut Cancel::never())
            .await
            .unwrap();

        let path = network_path(3, "Cafe", kind);
        assert_eq!(iwd.calls(), with_agent(format!("Connect {path}")));
    }
}

#[tokio::test]
async fn a_saved_profile_does_not_make_an_open_network_with_its_name_known() {
    let (_bus, _iwd, backend) = start(
        vec![station(3, vec![network("Cafe", "open", -4000)])],
        vec![("Cafe", "psk")],
    )
    .await;

    assert!(!listed(&backend, "Cafe").await.is_known());
}

#[tokio::test]
async fn names_the_interface_of_the_adapter_in_the_row() {
    let (_bus, _iwd, backend) = start(
        vec![
            station(3, vec![network("first", "psk", -4000).connected()]),
            station(4, vec![network("second", "psk", -4000).connected()]),
        ],
        Vec::new(),
    )
    .await;

    for (ssid, interface) in [("first", "wlan3"), ("second", "wlan4")] {
        let row = listed(&backend, ssid).await;
        assert_eq!(row.objects.interface, interface);
    }
}

#[tokio::test]
async fn disconnects_the_connected_station() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).connected()])],
        Vec::new(),
    )
    .await;

    let home = listed(&backend, "home").await;
    backend.disconnect_network(&home).await.unwrap();

    assert_eq!(iwd.calls(), [format!("Disconnect {}", station_path(3))]);
    assert_eq!(iwd.station_state(3), "disconnected");
}

#[tokio::test]
async fn disconnecting_leaves_a_station_alone_that_has_moved_to_another_network() {
    let (_bus, iwd, backend) = start(
        vec![station(
            3,
            vec![
                network("home", "psk", -4000).connected(),
                network("work", "psk", -5000).known(),
            ],
        )],
        Vec::new(),
    )
    .await;
    let home = listed(&backend, "home").await;
    connect(&backend, "work", "").await.unwrap();

    let message = error(backend.disconnect_network(&home).await);

    assert!(message.contains("not connected"), "{message}");
    assert_eq!(iwd.station_state(3), "connected");
}

#[tokio::test]
async fn disconnects_the_station_of_the_chosen_row() {
    let (_bus, iwd, backend) = start(
        vec![
            station(3, vec![network("first", "psk", -4000).connected()]),
            station(4, vec![network("second", "psk", -4000).connected()]),
        ],
        Vec::new(),
    )
    .await;

    let second = listed(&backend, "second").await;
    backend.disconnect_network(&second).await.unwrap();

    assert_eq!(iwd.calls(), [format!("Disconnect {}", station_path(4))]);
    assert_eq!(iwd.station_state(3), "connected");
}

#[tokio::test]
async fn disconnects_a_roaming_station() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).connected()]).state("roaming")],
        Vec::new(),
    )
    .await;

    let home = listed(&backend, "home").await;
    backend.disconnect_network(&home).await.unwrap();

    assert_eq!(iwd.station_state(3), "disconnected");
}

#[tokio::test]
async fn forgets_the_saved_profile_of_a_visible_network() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).known()])],
        Vec::new(),
    )
    .await;

    let home = listed(&backend, "home").await;
    backend.forget_network(&home).await.unwrap();

    assert_eq!(
        iwd.calls(),
        [format!("Forget {}", known_path("home", "psk"))]
    );
    assert!(!iwd.is_saved("home", "psk"));
}

#[tokio::test]
async fn a_network_saved_after_it_was_listed_can_be_forgotten_once_it_is_listed_again() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000)])],
        Vec::new(),
    )
    .await;
    let before = listed(&backend, "home").await;
    connect(&backend, "home", "correct horse").await.unwrap();

    assert!(backend.forget_network(&before).await.is_err());
    assert!(iwd.is_saved("home", "psk"));

    let after = listed(&backend, "home").await;
    backend.forget_network(&after).await.unwrap();
    assert_eq!(
        iwd.calls().last(),
        Some(&format!("Forget {}", known_path("home", "psk")))
    );
}

#[tokio::test]
async fn a_confirmation_survives_a_refresh_only_while_its_network_is_listed() {
    let (_bus, iwd, backend) = start(
        vec![station(
            3,
            vec![
                network("Cafe", "psk", -6000).known(),
                network("Cafe", "open", -4000).known(),
            ],
        )],
        Vec::new(),
    )
    .await;
    let [_, secured] = twins(&backend).await;
    let mut app = App::new(Bus::default());
    let refresh = async |app: &mut App| {
        let rows = backend.get_networks().await.unwrap();
        list_networks(app, rows);
    };
    refresh(&mut app).await;
    app.next_selection();

    app.forget_selected_network();
    refresh(&mut app).await;
    assert_eq!(
        app.submit_confirmation(),
        Some(SelectedNetworkAction::Forget { network: secured })
    );

    app.forget_selected_network();
    iwd.lose(&network_path(3, "Cafe", "psk"));
    refresh(&mut app).await;
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert_eq!(app.submit_confirmation(), None);
}

#[tokio::test]
async fn forgetting_the_connected_network_takes_the_station_offline() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("home", "psk", -4000).connected()])],
        Vec::new(),
    )
    .await;

    let home = listed(&backend, "home").await;
    backend.forget_network(&home).await.unwrap();

    // The mock removes the profile after it replies, as iwd does.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while iwd.station_state(3) != "disconnected" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("station stayed connected");
}

#[tokio::test]
async fn forgetting_an_unsaved_network_says_that_it_has_no_profile() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("cafe", "open", -4000)])],
        Vec::new(),
    )
    .await;

    let cafe = listed(&backend, "cafe").await;
    let message = error(backend.forget_network(&cafe).await);

    assert!(message.contains("no saved profile"), "{message}");
    assert!(iwd.calls().is_empty());
}

#[tokio::test]
async fn an_unsaved_network_with_the_same_name_does_not_get_in_the_way_of_forgetting() {
    let (_bus, iwd, backend) = start(
        vec![station(
            3,
            vec![
                network("Cafe", "psk", -6000).known(),
                network("Cafe", "open", -4000),
            ],
        )],
        Vec::new(),
    )
    .await;
    let [_, secured] = twins(&backend).await;
    // The saved one goes out of range before the key is pressed.
    iwd.lose(&network_path(3, "Cafe", "psk"));

    backend.forget_network(&secured).await.unwrap();

    assert_eq!(
        iwd.calls(),
        [format!("Forget {}", known_path("Cafe", "psk"))]
    );
}

#[tokio::test]
async fn forgetting_an_unsaved_network_keeps_a_saved_one_with_the_same_name() {
    let (_bus, iwd, backend) = start(
        vec![station(3, vec![network("Cafe", "open", -4000)])],
        vec![("Cafe", "psk")],
    )
    .await;

    let open = listed(&backend, "Cafe").await;
    assert!(backend.forget_network(&open).await.is_err());

    assert!(iwd.calls().is_empty());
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

    let rows = backend.get_networks().await.unwrap();
    let names: Vec<_> = rows.iter().map(|network| network.ssid.as_str()).collect();
    assert_eq!(names, [RAW, TWIN]);

    connect(&backend, RAW, "correct horse").await.unwrap();
    let raw = listed(&backend, RAW).await;
    backend.forget_network(&raw).await.unwrap();

    let [register, connect, unregister] =
        with_agent(format!("Connect {}", network_path(3, RAW, "psk")));
    let forget = format!("Forget {}", known_path(RAW, "psk"));
    assert_eq!(iwd.calls(), [register, connect, unregister, forget]);
    assert!(iwd.is_saved(TWIN, "psk"));
}

#[tokio::test]
async fn the_listener_scans_lists_and_follows_station_changes() {
    let (bus, iwd, _) = start(
        vec![station(3, vec![network("home", "psk", -4000).known()])],
        Vec::new(),
    )
    .await;
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let actions_ended = watch::Sender::new(0);
    let bus = bus.bus(Timeouts::default());
    let listener = spawn_wifi_listener(bus, sender, actions_ended.subscribe());
    let networks = |event| match event {
        BackendEvent::WifiNetworksUpdated { networks, .. } => Some(networks),
        _ => None,
    };

    let listed = wait_for_event(&mut events, networks, async || {}).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(iwd.calls(), [format!("Scan {}", station_path(3))]);

    // Well inside the 30 second poll, so only the signal can bring this.
    iwd.set_station_state(3, "disconnected").await;
    wait_for_event(&mut events, networks, async || {}).await;
    listener.abort();
}

#[tokio::test]
async fn the_listener_reports_wifi_off_when_there_is_no_station() {
    let (bus, _iwd, _) = start(Vec::new(), Vec::new()).await;
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let actions_ended = watch::Sender::new(0);
    let bus = bus.bus(Timeouts::default());
    let listener = spawn_wifi_listener(bus, sender, actions_ended.subscribe());

    wait_for_event(
        &mut events,
        |event| matches!(event, BackendEvent::WifiTurnedOff).then_some(()),
        async || {},
    )
    .await;
    listener.abort();
}

#[tokio::test]
async fn each_adapter_has_its_own_connection() {
    let (_bus, iwd, backend) = start(
        vec![
            station(3, vec![network("home", "psk", -4000).connected()]),
            station(4, vec![network("cafe", "psk", -4000).connected()]),
            station(5, vec![network("home", "psk", -4000)]),
        ],
        Vec::new(),
    )
    .await;
    iwd.rename(5, "wifi0");

    for (interface, ssid) in [
        ("wlan3", Some("home")),
        ("wlan4", Some("cafe")),
        ("wifi0", None),
        ("wlan5", None),
    ] {
        let connected = backend.connected_ssid(interface).await.unwrap();
        assert_eq!(connected, ssid.map(Into::into), "{interface}");
    }
}

/// What one round of the Wi-Fi listener asks of iwd when it starts a scan: the state, the scan
/// and the list.
async fn calls_of_one_refresh(
    stations: Vec<Station>,
    out_of_range: Vec<(&'static str, &'static str)>,
) -> usize {
    let (_bus, iwd, backend) = start(stations, out_of_range).await;
    let before = iwd.call_count();
    backend.state().await.unwrap();
    backend.scan().await.unwrap();
    backend.get_networks().await.unwrap();
    iwd.call_count() - before
}

/// Names that live as long as the mock needs them.
fn names(prefix: &str, count: usize) -> Vec<&'static str> {
    let name = |index| &*String::leak(format!("{prefix}{index}"));
    (0..count).map(name).collect()
}

#[tokio::test]
async fn f4_one_refresh_needs_as_many_calls_whatever_iwd_lists() {
    let in_range = || {
        let networks = names("net", 40).into_iter();
        vec![station(
            3,
            networks.map(|ssid| network(ssid, "psk", -5000)).collect(),
        )]
    };
    let away = names("away", 20).into_iter().map(|ssid| (ssid, "psk"));

    // Each part reads all objects at once. Then scanning and listing need one call more each,
    // where there were 176 and 256 before (F4 in DESIGN.md).
    assert_eq!(calls_of_one_refresh(in_range(), Vec::new()).await, 5);
    assert_eq!(calls_of_one_refresh(in_range(), away.collect()).await, 5);
}

/// Each object that introspection finds from `/`, with the interfaces it lists. A node without
/// any is only on the way to others.
async fn introspected(
    connection: &zbus::Connection,
    owner: &str,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut objects = BTreeMap::new();
    let mut paths = vec!["/".to_owned()];
    while let Some(path) = paths.pop() {
        let xml = IntrospectableProxy::builder(connection)
            .destination(owner)
            .path(path.as_str())
            .build()
            .await
            .unwrap()
            .introspect()
            .await
            .unwrap();
        let named = |tag: &str| {
            let tag = format!("<{tag} name=\"");
            let names = xml.split(tag.as_str()).skip(1);
            names
                .map(|rest| rest.split('"').next().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let parent = path.trim_end_matches('/');
        paths.extend(
            named("node")
                .iter()
                .map(|child| format!("{parent}/{child}")),
        );
        let mut interfaces: BTreeSet<String> = named("interface").into_iter().collect();
        interfaces.remove("org.freedesktop.DBus.Introspectable");
        if !interfaces.is_empty() {
            objects.insert(path, interfaces);
        }
    }
    objects
}

#[tokio::test]
async fn f4_iwd_lists_all_its_objects_at_once_as_the_single_calls_report_them() {
    let (bus, iwd, _) = start(
        vec![
            station(
                3,
                vec![
                    network("home", "psk", -4000).connected(),
                    network("cafe", "open", -6400),
                ],
            ),
            station(
                4,
                vec![
                    network("home", "psk", -5000),
                    network("old", "wep", -7000).known(),
                ],
            ),
        ],
        vec![("away", "psk"), ("campus", "8021x")],
    )
    .await;
    let connection = bus.connect().await;
    let owner = iwd.owner().to_string();

    let managed = ObjectManagerProxy::builder(&connection)
        .destination(owner.as_str())
        .path("/")
        .build()
        .await
        .unwrap()
        .get_managed_objects()
        .await
        .unwrap();

    // The objects of ell's `collect_objects`: each one below `/` that has an interface, `/` too.
    let listed: BTreeMap<String, BTreeSet<String>> = managed
        .iter()
        .map(|(path, interfaces)| {
            let names = interfaces.keys().map(|name| name.to_string()).collect();
            (path.to_string(), names)
        })
        .collect();
    assert_eq!(listed, introspected(&connection, &owner).await);
    let mut expected = vec![
        "/".to_owned(),
        "/net/connman/iwd".to_owned(),
        "/net/connman/iwd/0".to_owned(),
        station_path(3),
        station_path(4),
        network_path(3, "home", "psk"),
        network_path(3, "cafe", "open"),
        network_path(4, "home", "psk"),
        network_path(4, "old", "wep"),
    ];
    for (ssid, kind) in [
        ("home", "psk"),
        ("old", "wep"),
        ("away", "psk"),
        ("campus", "8021x"),
    ] {
        expected.push(known_path(ssid, kind));
    }
    expected.sort();
    assert_eq!(listed.keys().cloned().collect::<Vec<_>>(), expected);
    // iwd adds `Properties` to each object itself, and ell `ObjectManager` to `/`.
    let interfaces = |path: &str| {
        let names = listed[path].iter().map(String::as_str);
        names
            .filter(|name| *name != "org.freedesktop.DBus.Properties")
            .collect::<Vec<_>>()
    };
    for (path, names) in &listed {
        let properties = names.contains("org.freedesktop.DBus.Properties");
        assert_eq!(properties, path != "/", "{path}");
    }
    assert_eq!(interfaces("/"), ["org.freedesktop.DBus.ObjectManager"]);
    assert_eq!(
        interfaces("/net/connman/iwd"),
        ["net.connman.iwd.AgentManager", "net.connman.iwd.Daemon"]
    );
    assert_eq!(
        interfaces("/net/connman/iwd/0"),
        ["net.connman.iwd.Adapter"]
    );
    assert_eq!(
        interfaces(&station_path(4)),
        ["net.connman.iwd.Device", "net.connman.iwd.Station"]
    );
    assert_eq!(
        interfaces(&network_path(4, "old", "wep")),
        ["net.connman.iwd.Network"]
    );
    assert_eq!(
        interfaces(&known_path("away", "psk")),
        ["net.connman.iwd.KnownNetwork"]
    );

    for (path, interfaces) in &managed {
        let properties = PropertiesProxy::builder(&connection)
            .destination(owner.as_str())
            .path(path)
            .build()
            .await
            .unwrap();
        for (interface, values) in interfaces {
            let all = properties.get_all(interface.as_ref()).await.unwrap();
            assert_eq!(&all, values, "{path} {interface}");
            for (name, value) in values {
                let single = properties.get(interface.as_ref(), name).await.unwrap();
                assert_eq!(&single, value, "{path} {interface} {name}");
            }
        }
    }

    // What a refresh reads, in one reply. A getter that declines leaves its property out.
    let properties = |path: String, interface: &str| {
        let (_, interfaces) = managed.iter().find(|(p, _)| p.as_str() == path).unwrap();
        let (_, values) = interfaces
            .iter()
            .find(|(i, _)| i.as_str() == interface)
            .unwrap();
        values
    };
    let network = |path| properties(path, "net.connman.iwd.Network");
    let profile = network(network_path(4, "old", "wep"))["KnownNetwork"].try_clone();
    let profile = OwnedObjectPath::try_from(profile.unwrap()).unwrap();
    assert_eq!(profile.as_str(), known_path("old", "wep"));
    assert!(!network(network_path(3, "cafe", "open")).contains_key("KnownNetwork"));
    let station = |index| properties(station_path(index), "net.connman.iwd.Station");
    assert!(station(3).contains_key("ConnectedNetwork"));
    assert!(!station(4).contains_key("ConnectedNetwork"));
}
