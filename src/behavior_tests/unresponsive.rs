//! netui with a bus or a service that hangs or takes its time, and canceling an action.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use tokio::sync::{
    mpsc,
    oneshot::{self, error::TryRecvError},
    watch,
};
use zbus::OwnedObjectPath;

use super::{
    Harness, connected, known, list_networks,
    mock_bus::{
        PrivateBus, SilentBus,
        iwd::{MockIwd, Network, Radio, RunningIwd, network, network_path, station, station_path},
        networkd::{MockNetworkd, link},
        wait_for_event,
        wpa_supplicant::{Bss, MockWpaSupplicant, profile_path},
    },
    secured,
};
use crate::{
    BACKEND_EVENT_CHANNEL_CAPACITY, Netui,
    actions::Actions,
    app::{App, ConfirmAction, InputMode},
    backend::{
        BackendError, WifiBackend,
        bus::{Bus, Cancel, Timeouts},
        detect_wifi_backend, disconnect_network, forget_network, initiate_connection, networkd,
        require_profile_support, spawn_wifi_listener,
    },
    event::{BackendEvent, Source},
    model::{WifiNetwork, WifiService},
    run_app,
};

/// Longer than anything here should take, so that a test fails instead of hanging.
const PATIENCE: Duration = Duration::from_secs(10);

/// Long enough for a mock that answers, and short enough to wait for one that does not.
const SHORT: Timeouts = Timeouts {
    call: Duration::from_millis(500),
    join: Duration::from_secs(5),
    authorize: Duration::from_millis(500),
    cancel: Duration::from_millis(1500),
    settle: Duration::from_millis(100),
    check: Duration::from_millis(500),
    keep: Duration::from_millis(500),
    exit: Duration::from_millis(500),
};

fn millis(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, work)
        .await
        .expect("netui still waits")
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

/// One station with these networks. The bus is returned first so that it is dropped last.
async fn start(networks: Vec<Network>) -> (PrivateBus, RunningIwd, Bus) {
    let private = PrivateBus::start();
    let iwd = MockIwd::start(&private, vec![station(3, networks)], Vec::new()).await;
    let bus = private.bus(SHORT);
    (private, iwd, bus)
}

async fn backend(bus: &Bus) -> Box<dyn WifiBackend> {
    detect_wifi_backend(bus, bus.timeouts.call)
        .await
        .unwrap()
        .expect("a running backend")
}

async fn rows(bus: &Bus) -> Vec<WifiNetwork> {
    backend(bus).await.get_networks().await.unwrap()
}

async fn row(bus: &Bus, ssid: &str) -> WifiNetwork {
    let mut rows = rows(bus).await;
    rows.retain(|row| row.ssid == ssid);
    rows.pop().expect("a row with that name")
}

fn calls_to(iwd: &RunningIwd, method: &str) -> usize {
    let calls = iwd.calls();
    calls.iter().filter(|call| call.starts_with(method)).count()
}

/// An `App` on a mock bus, driven by keys and by what its own tasks report.
struct Session {
    netui: Netui,
}

impl Session {
    async fn start(bus: &Bus) -> Self {
        let mut netui = Netui::new(bus.clone());
        list_networks(&mut netui.app, rows(bus).await);
        Self { netui }
    }

    fn press(&mut self, code: KeyCode) {
        self.netui.handle_terminal_event(key(code));
    }

    async fn until_idle(&mut self) {
        soon(async {
            while self.netui.app.is_busy() {
                let event = self.netui.recv_backend_event().await.expect("event");
                self.netui.apply_backend_event(event);
            }
        })
        .await;
    }

    /// Apply everything that is reported during `time`.
    async fn listen_for(&mut self, time: Duration) {
        let _ = tokio::time::timeout(time, async {
            loop {
                let event = self.netui.recv_backend_event().await.expect("event");
                self.netui.apply_backend_event(event);
            }
        })
        .await;
    }
}

// Startup

#[tokio::test]
async fn b5_the_screen_and_the_keys_work_while_the_bus_does_not_answer() {
    let control_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

    for quit in [key(KeyCode::Char('q')), key(KeyCode::Esc), control_c] {
        let silent = SilentBus::start();
        let mut netui = Netui::new(silent.bus(Timeouts::default()));
        let mut terminal = Terminal::new(TestBackend::new(136, 8)).expect("test terminal");
        // One per tick. The empty ones leave time for the backends to hang.
        let mut input = VecDeque::from([None, None, Some(key(KeyCode::Char('6'))), None]);
        input.push_back(Some(quit));

        let started = Instant::now();
        netui.start_backends();
        let mut pause = false;
        let next_event = || {
            // `run_app` asks again until there is nothing left for this tick.
            pause = !pause;
            Ok(if pause {
                input.pop_front().expect("netui should have quit")
            } else {
                None
            })
        };
        soon(run_app(&mut terminal, &mut netui, next_event))
            .await
            .unwrap();

        assert!(started.elapsed() < Timeouts::default().call);
        let screen = terminal.backend().to_string();
        assert!(screen.contains("Network Connections"), "{screen}");
        assert!(screen.contains("IPv6 display: enabled"), "{screen}");
    }
}

/// The next event of the services, not the one of the profiles that were read at the start.
async fn backend_event(netui: &mut Netui) -> BackendEvent {
    loop {
        let event = soon(netui.recv_backend_event()).await.expect("event");
        if !matches!(event, BackendEvent::ProfilesRead { .. }) {
            return event;
        }
    }
}

#[tokio::test]
async fn startup_reports_a_silent_bus_and_goes_on_trying() {
    let silent = SilentBus::start();
    let private = PrivateBus::start();
    let _iwd = MockIwd::start(
        &private,
        vec![station(3, vec![network("home", "psk", -4000)])],
        Vec::new(),
    )
    .await;
    let _networkd = MockNetworkd::start(&private, vec![link(2, "eth0", "ether")]).await;
    let mut netui = Netui::new(silent.bus(SHORT));

    netui.start_backends();
    let reported = backend_event(&mut netui).await;
    assert!(matches!(
        &reported,
        BackendEvent::Failed { error, .. } if error == "timed out: the system bus did not answer"
    ));
    netui.apply_backend_event(reported);
    assert!(netui.app.status_is_error());

    silent.becomes(&private);
    soon(async {
        while netui.app.wifi_networks().is_empty()
            || netui.app.interfaces().is_empty()
            || netui.app.status_is_error()
        {
            let event = netui.recv_backend_event().await.expect("event");
            netui.apply_backend_event(event);
        }
    })
    .await;
    assert_eq!(netui.app.status_message(), "Ready");
}

#[tokio::test]
async fn a_silent_iwd_does_not_hold_up_networkd() {
    let private = PrivateBus::start();
    let _iwd = private.serve_silence("net.connman.iwd").await;
    let _networkd = MockNetworkd::start(&private, vec![link(2, "eth0", "ether")]).await;
    // iwd is still being waited for when the links arrive.
    let mut netui = Netui::new(private.bus(Timeouts::default()));

    netui.start_backends();
    let event = backend_event(&mut netui).await;
    netui.apply_backend_event(event);

    assert_eq!(netui.app.interfaces().len(), 1);
}

// Timeouts

/// Every operation ends, whichever service hangs.
#[tokio::test]
async fn no_operation_waits_forever_for_a_silent_service() {
    for (service, listed_by) in [
        ("net.connman.iwd", WifiService::Iwd),
        ("fi.w1.wpa_supplicant1", WifiService::WpaSupplicant),
    ] {
        let private = PrivateBus::start();
        let _service = private.serve_silence(service).await;
        let bus = private.bus(SHORT);
        let mut home = connected("home", 80);
        // A row of another service is refused before anything is asked.
        home.objects.service = listed_by;
        let backend = backend(&bus).await;

        let results = soon(async {
            [
                backend.scan().await,
                backend.get_networks().await.map(|_| ()),
                forget_network(&bus, &home, &mut Cancel::never()).await,
            ]
        })
        .await;

        for result in results {
            assert!(
                matches!(result, Err(BackendError::Timeout(_))),
                "{result:?}"
            );
        }
    }

    let private = PrivateBus::start();
    let _iwd = private.serve_silence("net.connman.iwd").await;
    let bus = private.bus(SHORT);
    let home = connected("home", 80);
    let supported = soon(require_profile_support(&bus, &home, true)).await;
    assert!(supported.unwrap_err().is_timeout());
    let mut cancel = Cancel::never();
    let connect = initiate_connection(&bus, &home, "".into(), &mut cancel);
    assert!(soon(connect).await.unwrap_err().is_timeout());
    let disconnect = disconnect_network(&bus, &home, &mut cancel);
    assert!(soon(disconnect).await.unwrap_err().is_timeout());
}

#[tokio::test]
async fn networkd_that_does_not_answer_is_an_error() {
    let private = PrivateBus::start();
    let _networkd = private.serve_silence("org.freedesktop.network1").await;
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);

    let listener = networkd::spawn_listener(private.bus(SHORT), sender);

    let error = |event| match event {
        BackendEvent::Failed {
            source: Source::Networkd,
            error,
        } => Some(error),
        _ => None,
    };
    // Again and again, not only once.
    for _ in 0..2 {
        let error = wait_for_event(&mut events, error, async || {}).await;
        assert_eq!(error, "timed out: systemd-networkd did not answer");
    }
    listener.abort();
}

/// iwd stops answering at one point of a refresh. Leaving out what could not be read would
/// show an empty list, or a saved network as an unsaved one.
#[tokio::test]
async fn a_list_that_could_not_be_read_in_full_is_an_error() {
    for call in ["GetManagedObjects", "GetOrderedNetworks"] {
        let (_private, iwd, bus) = start(vec![
            network("home", "psk", -4000).known(),
            network("work", "psk", -5000),
        ])
        .await;
        let backend = backend(&bus).await;
        iwd.silence(call);

        let started = Instant::now();
        let result = soon(backend.get_networks()).await;

        assert!(matches!(result, Err(BackendError::Timeout(_))), "{call}");
        // It gave up at the first one, instead of waiting for each network.
        assert!(started.elapsed() < SHORT.call * 2, "{call}");
    }
}

/// The limit is for one answer, not for the whole list.
#[tokio::test]
async fn a_slow_iwd_still_gets_its_networks_listed() {
    let (_private, iwd, bus) = start(vec![
        network("home", "psk", -4000).known(),
        network("work", "psk", -5000),
    ])
    .await;
    let backend = backend(&bus).await;
    for call in ["GetManagedObjects", "GetOrderedNetworks"] {
        iwd.delay(call, millis(300));
    }

    let started = Instant::now();
    assert_eq!(backend.get_networks().await.unwrap().len(), 2);
    assert!(started.elapsed() > SHORT.call);
}

#[tokio::test]
async fn a_scan_that_gets_no_answer_stops_blocking_the_keys() {
    let (_private, iwd, bus) = start(vec![network("home", "psk", -4000)]).await;
    iwd.silence("Scan");
    let (sender, mut events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let actions_ended = watch::Sender::new(0);
    let listener = spawn_wifi_listener(bus, sender, actions_ended.subscribe());

    let scanning = |event| match event {
        BackendEvent::WifiScanStateChanged(scanning) => Some(scanning),
        _ => None,
    };
    assert!(wait_for_event(&mut events, scanning, async || {}).await);
    let started = Instant::now();
    assert!(!wait_for_event(&mut events, scanning, async || {}).await);
    assert!(started.elapsed() < SHORT.call * 2);
    listener.abort();
}

#[tokio::test]
async fn joining_a_network_may_take_longer_than_other_calls() {
    let (_private, iwd, bus) = start(vec![network("home", "psk", -4000)]).await;
    let home = row(&bus, "home").await;
    iwd.set_radio(Radio {
        joining: SHORT.call * 2,
        ..Radio::default()
    });

    let mut cancel = Cancel::never();
    initiate_connection(&bus, &home, "correct horse".into(), &mut cancel)
        .await
        .unwrap();

    assert_eq!(iwd.station_state(3), "connected");
}

#[tokio::test]
async fn joining_ends_at_its_own_limit_and_iwd_stops_too() {
    let (private, iwd, bus) = start(vec![network("home", "psk", -4000)]).await;
    let home = row(&bus, "home").await;
    iwd.set_radio(Radio {
        joining: PATIENCE * 2,
        ..Radio::default()
    });
    let bus = private.bus(Timeouts {
        join: millis(700),
        ..bus.timeouts
    });

    let mut cancel = Cancel::never();
    let connect = initiate_connection(&bus, &home, "correct horse".into(), &mut cancel);
    let error = soon(connect).await.unwrap_err();

    assert!(error.is_timeout(), "{error}");
    assert_eq!(iwd.station_state(3), "disconnected");
    assert_eq!(iwd.registered_agents(), 0);
}

// Canceling

/// Starts to connect, and cancels when iwd has received `call`.
async fn cancel_at(
    iwd: &RunningIwd,
    bus: &Bus,
    network: &WifiNetwork,
    call: &str,
) -> (Result<(), BackendError>, Duration) {
    let (handle, mut cancel) = Cancel::new();
    let connect = initiate_connection(bus, network, "correct horse".into(), &mut cancel);
    let mut canceled = Instant::now();
    let (result, ()) = soon(async {
        tokio::join!(connect, async {
            iwd.received(call).await;
            tokio::time::sleep(millis(50)).await;
            canceled = Instant::now();
            handle.cancel();
        })
    })
    .await;
    (result, canceled.elapsed())
}

#[tokio::test]
async fn canceling_a_connection_makes_iwd_stop() {
    let (_private, iwd, bus) = start(vec![network("home", "psk", -4000)]).await;
    let home = row(&bus, "home").await;
    iwd.set_radio(Radio {
        joining: millis(800),
        ..Radio::default()
    });

    let connect = format!("Connect {}", network_path(3, "home", "psk"));
    let (result, _) = cancel_at(&iwd, &bus, &home, &connect).await;

    assert!(matches!(result, Err(BackendError::Canceled)), "{result:?}");
    assert_eq!(calls_to(&iwd, "Disconnect"), 1);
    assert_eq!(iwd.registered_agents(), 0);
    // Not only for now: iwd does not connect later either.
    tokio::time::sleep(millis(1000)).await;
    assert_eq!(iwd.station_state(3), "disconnected");

    // Nothing is left that gets in the way of the next attempt.
    let mut cancel = Cancel::never();
    initiate_connection(&bus, &home, "correct horse".into(), &mut cancel)
        .await
        .unwrap();
    assert_eq!(iwd.station_state(3), "connected");
}

/// iwd refuses `Disconnect` at that point, and then goes on to connect.
#[tokio::test]
async fn canceling_works_while_iwd_leaves_the_previous_network() {
    let (_private, iwd, bus) = start(vec![
        network("home", "psk", -4000).known(),
        network("work", "psk", -5000).connected(),
    ])
    .await;
    let home = row(&bus, "home").await;
    iwd.set_radio(Radio {
        leaving: millis(300),
        joining: PATIENCE * 2,
        ..Radio::default()
    });

    let connect = format!("Connect {}", network_path(3, "home", "psk"));
    let (result, _) = cancel_at(&iwd, &bus, &home, &connect).await;

    assert!(matches!(result, Err(BackendError::Canceled)), "{result:?}");
    assert!(calls_to(&iwd, "Disconnect") > 1);
    assert_eq!(iwd.station_state(3), "disconnected");
}

#[tokio::test]
async fn canceling_works_although_iwd_never_ends_the_interrupted_call() {
    let (_private, iwd, bus) = start(vec![network("home", "psk", -4000)]).await;
    let home = row(&bus, "home").await;
    iwd.set_radio(Radio {
        joining: PATIENCE * 2,
        joining_is_dhcp: true,
        ..Radio::default()
    });

    let connect = format!("Connect {}", network_path(3, "home", "psk"));
    let (result, _) = cancel_at(&iwd, &bus, &home, &connect).await;

    assert!(matches!(result, Err(BackendError::Canceled)), "{result:?}");
    assert_eq!(iwd.station_state(3), "disconnected");
}

/// Before `Connect` there is nothing to undo, and `Disconnect` would only end the
/// connection that is still up.
#[tokio::test]
async fn canceling_before_iwd_was_asked_to_connect_keeps_the_old_connection() {
    for call in ["GetOrderedNetworks", "RegisterAgent"] {
        let (private, iwd, _) = start(vec![
            network("home", "psk", -4000),
            network("work", "psk", -5000).connected(),
        ])
        .await;
        let bus = private.bus(Timeouts::default());
        let home = row(&bus, "home").await;
        iwd.silence(call);

        let path = match call {
            "RegisterAgent" => "/net/connman/iwd".into(),
            _ => station_path(3),
        };
        let (result, took) = cancel_at(&iwd, &bus, &home, &format!("{call} {path}")).await;

        assert!(matches!(result, Err(BackendError::Canceled)), "{result:?}");
        assert!(took < millis(500), "{took:?}");
        assert_eq!(calls_to(&iwd, "Connect "), 0);
        assert_eq!(calls_to(&iwd, "Disconnect"), 0);
        assert_eq!(iwd.station_state(3), "connected");
    }
}

#[tokio::test]
async fn netui_says_so_if_iwd_does_not_confirm_that_it_stopped() {
    let (_private, iwd, bus) = start(vec![network("home", "psk", -4000).known()]).await;
    let home = row(&bus, "home").await;
    iwd.silence("Connect");
    iwd.silence("Disconnect");

    let connect = format!("Connect {}", network_path(3, "home", "psk"));
    let (result, took) = cancel_at(&iwd, &bus, &home, &connect).await;

    let error = result.unwrap_err();
    assert!(
        matches!(error, BackendError::StopUnconfirmed { .. }),
        "{error}"
    );
    assert!(took < SHORT.cancel + millis(500), "{took:?}");
}

/// Otherwise the profile would be gone only until wpa_supplicant starts again.
#[tokio::test]
async fn canceling_does_not_leave_a_profile_half_forgotten() {
    let private = PrivateBus::start();
    let home = Bss {
        ssid: b"home",
        signal: -40,
        key_mgmt: &["wpa-psk"],
    };
    let interfaces = vec![(vec![home], vec![("\"home\"", "WPA-PSK")])];
    let wpa_supplicant = MockWpaSupplicant::start(&private, interfaces).await;
    wpa_supplicant.delay_removal(millis(300));
    let bus = private.bus(SHORT);
    let home = row(&bus, "home").await;
    let remove = format!("RemoveNetwork {}", profile_path(0, 0));

    let (handle, mut cancel) = Cancel::new();
    let (result, ()) = tokio::join!(forget_network(&bus, &home, &mut cancel), async {
        soon(async {
            while !wpa_supplicant.calls().contains(&remove) {
                tokio::time::sleep(millis(5)).await;
            }
        })
        .await;
        handle.cancel();
    });

    assert!(matches!(result, Err(BackendError::Canceled)), "{result:?}");
    assert_eq!(wpa_supplicant.calls(), std::slice::from_ref(&remove));
    tokio::time::sleep(millis(600)).await;
    assert_eq!(wpa_supplicant.calls(), [remove, "SaveConfig 0".into()]);
}

#[tokio::test]
async fn escape_cancels_a_connection_without_quitting() {
    let (_private, iwd, bus) = start(vec![network("home", "psk", -4000).known()]).await;
    iwd.set_radio(Radio {
        joining: PATIENCE * 2,
        ..Radio::default()
    });
    let mut session = Session::start(&bus).await;

    session.press(KeyCode::Enter);
    let connect = format!("Connect {}", network_path(3, "home", "psk"));
    iwd.received(&connect).await;
    session.press(KeyCode::Esc);
    assert_eq!(session.netui.app.status_message(), "Canceling...");
    // Impatient, but still not a reason to quit.
    session.press(KeyCode::Esc);
    session.until_idle().await;

    assert!(!session.netui.app.should_quit());
    assert_eq!(
        session.netui.app.status_message(),
        "Connection to home canceled"
    );
    assert!(!session.netui.app.status_is_error());
    assert_eq!(iwd.station_state(3), "disconnected");
}

/// iwd answers after the user has canceled and moved on.
#[tokio::test]
async fn a_late_answer_changes_neither_the_status_nor_an_open_dialog() {
    let (private, iwd, _) = start(vec![network("home", "psk", -4000).connected()]).await;
    let bus = private.bus(Timeouts::default());
    let mut session = Session::start(&bus).await;
    iwd.delay("Disconnect", millis(400));

    session.press(KeyCode::Enter);
    session.press(KeyCode::Char('y'));
    iwd.received(&format!("Disconnect {}", station_path(3)))
        .await;
    session.press(KeyCode::Esc);
    session.until_idle().await;
    assert_eq!(
        session.netui.app.status_message(),
        "Stopped waiting, home may still disconnect"
    );

    session.press(KeyCode::Char('d'));
    let is_open = |app: &App| {
        matches!(
            app.input_mode(),
            InputMode::Confirm {
                action: ConfirmAction::Forget,
                ..
            }
        ) && app.status_message() == "Forget home?"
    };
    assert!(is_open(&session.netui.app));
    session.listen_for(millis(800)).await;
    assert!(is_open(&session.netui.app));

    // And one that was closed stays closed.
    session.press(KeyCode::Char('n'));
    session.listen_for(millis(200)).await;
    assert_eq!(session.netui.app.input_mode(), &InputMode::Normal);
    assert_eq!(session.netui.app.status_message(), "Forget canceled");
}

// Lists that are out of date

#[test]
fn a_list_from_before_the_last_action_is_ignored() {
    let mut harness = Harness::new();
    harness.networks(vec![connected("home", 80)]);
    let actions_seen = *harness.app.actions_ended().borrow();

    assert!(harness.app.begin_action());
    harness.apply(BackendEvent::ActionCompleted(Ok("done".into())));
    harness.networks(vec![known("home", 80)]);
    harness.apply(BackendEvent::WifiNetworksUpdated {
        networks: vec![connected("home", 80)],
        actions_seen,
    });

    assert_eq!(harness.app.wifi_networks(), [known("home", 80)]);
}

/// The listener reads "connected", and is still busy reading when the user disconnects.
#[tokio::test]
async fn a_slow_list_does_not_bring_back_what_an_action_has_changed() {
    let (private, iwd, _) = start(vec![network("home", "psk", -4000).connected()]).await;
    let bus = private.bus(Timeouts::default());
    let mut session = Session::start(&bus).await;
    // Read last, after `Connected`.
    iwd.delay("GetOrderedNetworks", millis(500));
    let listener = spawn_wifi_listener(
        bus.clone(),
        session.netui.actions.events.clone(),
        session.netui.app.actions_ended(),
    );
    iwd.received(&format!("Scan {}", station_path(3))).await;
    tokio::time::sleep(millis(100)).await;

    // The scan that the listener started does not matter here.
    session
        .netui
        .apply_backend_event(BackendEvent::WifiScanStateChanged(false));
    session.press(KeyCode::Enter);
    session.press(KeyCode::Char('y'));
    session.until_idle().await;
    assert_eq!(session.netui.app.status_message(), "Disconnected from home");

    // Every list from here on is the new one, and it comes without waiting for the next
    // regular refresh.
    list_networks(&mut session.netui.app, vec![secured("marker", 1)]);
    soon(async {
        while session.netui.app.wifi_networks()[0].ssid == "marker" {
            let event = session.netui.recv_backend_event().await.expect("event");
            session.netui.apply_backend_event(event);
        }
    })
    .await;
    assert!(!session.netui.app.wifi_networks()[0].connected);
    listener.abort();
}

#[tokio::test]
async fn a_new_connection_ends_the_dns_policy_of_the_previous_one() {
    let (events, mut said) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
    let mut actions = Actions::new(Bus::default(), events);
    let adapter = secured("home", 80).objects.adapter;
    let other = "/adapter/other".try_into().expect("object path");
    // `ended` is done once the work of the action is dropped.
    let mut start = |adapter: &OwnedObjectPath| {
        let (held, ended) = oneshot::channel::<()>();
        actions.start(Some(adapter.clone()), |_| async move {
            let _held = held;
            std::future::pending().await
        });
        ended
    };

    let previous = start(&adapter);
    let mut elsewhere = start(&other);
    let mut current = start(&adapter);

    assert!(soon(previous).await.is_err());
    let event = soon(said.recv()).await.expect("an event");
    let shown = "[DNS] Stopped waiting for DoT because of a new action";
    assert!(matches!(event, BackendEvent::Log(text) if text == shown));
    assert!(said.try_recv().is_err());
    assert_eq!(current.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(elsewhere.try_recv(), Err(TryRecvError::Empty));
}
