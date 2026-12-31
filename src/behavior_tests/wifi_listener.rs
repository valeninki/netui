//! What the Wi-Fi listener reports, event by event, against the mocks on a private bus. The two
//! services share one loop, so this also pins where they differ.

use std::time::{Duration, Instant};

use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use super::mock_bus::{
    PrivateBus, SilentBus,
    iwd::{MockIwd, RunningIwd, network, station},
    wait_for_event,
    wpa_supplicant::{Bss, MockWpaSupplicant},
};
use crate::{
    app::BACKEND_EVENT_CHANNEL_CAPACITY,
    backend::{
        bus::{Bus, Cancel, Timeouts},
        detect_wifi_backend, disconnect_network, forget_network, has_saved_namesake,
        initiate_connection, require_connection, spawn_wifi_listener,
    },
    event::BackendEvent,
    model::WifiNetwork,
};

/// A listener whose events are read as short texts.
struct Listener {
    events: mpsc::Receiver<BackendEvent>,
    actions_ended: watch::Sender<u64>,
    task: JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Listener {
    fn start(bus: Bus) -> Self {
        let (sender, events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
        let actions_ended = watch::Sender::new(0);
        let task = spawn_wifi_listener(bus, sender, actions_ended.subscribe());
        Self {
            events,
            actions_ended,
            task,
        }
    }

    async fn expect(&mut self, expected: &[&str]) {
        let mut seen = Vec::new();
        for _ in expected {
            let next = wait_for_event(&mut self.events, |event| Some(text(event)), async || {});
            seen.push(next.await);
        }
        assert_eq!(seen, expected);
    }

    /// Skips everything before the event with this text.
    async fn until(&mut self, expected: &str) {
        let is_expected = |event| (text(event) == expected).then_some(());
        wait_for_event(&mut self.events, is_expected, async || {}).await;
    }

    /// The texts of everything that is reported during `time`.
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

fn text(event: BackendEvent) -> String {
    match event {
        BackendEvent::WifiScanStateChanged(scanning) => format!("scanning: {scanning}"),
        BackendEvent::WifiTurnedOff => "off".into(),
        BackendEvent::WifiServiceLeft { stopped } => format!("left, stopped: {stopped:?}"),
        BackendEvent::Log(message) => message,
        BackendEvent::WifiNetworksUpdated {
            networks,
            actions_seen,
        } => format!("{} networks, {actions_seen} actions", networks.len()),
        BackendEvent::Recovered(source) => format!("{source:?} works"),
        BackendEvent::Failed { source, error } => format!("{source:?}: {error}"),
        event => format!("{event:?}"),
    }
}

/// The limit for calls is short enough to wait for one that gets no answer.
fn listen(private: &PrivateBus) -> Listener {
    Listener::start(private.bus(Timeouts {
        call: Duration::from_millis(500),
        ..Timeouts::default()
    }))
}

/// One station that sees one network, and what the listener reports after `prepare`.
async fn iwd_reports(state: &'static str, prepare: impl FnOnce(&RunningIwd), expected: &[&str]) {
    let private = PrivateBus::start();
    let stations = vec![station(3, vec![network("home", "psk", -4000)]).state(state)];
    let iwd = MockIwd::start(&private, stations, Vec::new()).await;
    prepare(&iwd);
    listen(&private).expect(expected).await;
}

const HOME: Bss = Bss {
    ssid: b"home",
    signal: -40,
    key_mgmt: &["wpa-psk"],
};

/// The same for one interface of wpa_supplicant.
async fn wpa_supplicant_reports(prepare: impl FnOnce(&MockWpaSupplicant), expected: &[&str]) {
    let private = PrivateBus::start();
    let interfaces = vec![(vec![HOME], Vec::new())];
    let mock = MockWpaSupplicant::start(&private, interfaces).await;
    prepare(&mock);
    let mut listener = listen(&private);
    listener.expect(expected).await;
}

#[tokio::test]
async fn a_scan_is_requested_before_the_first_list() {
    let expected = ["scanning: true", "WifiScan works", "1 networks, 0 actions"];

    iwd_reports("disconnected", |_| {}, &expected).await;
    // iwd refuses with `InProgress` while it connects.
    iwd_reports("connecting", |_| {}, &expected).await;
    wpa_supplicant_reports(|_| {}, &expected).await;
    wpa_supplicant_reports(|mock| mock.fail_scans("InProgress"), &expected).await;
}

#[tokio::test]
async fn wpa_supplicant_is_read_again_after_a_signal_and_after_an_action() {
    let private = PrivateBus::start();
    let interfaces = vec![(vec![HOME], Vec::new())];
    let mock = MockWpaSupplicant::start(&private, interfaces).await;
    let mut listener = listen(&private);
    listener
        .expect(&[
            "scanning: true",
            "WifiScan works",
            "1 networks, 0 actions",
            "scanning: false",
        ])
        .await;

    // Well inside the 30 second poll, and the next scan request is not due yet.
    mock.announce_scan(0).await;
    listener.until("1 networks, 0 actions").await;

    listener.actions_ended.send_replace(1);
    listener.until("1 networks, 1 actions").await;
    assert_eq!(mock.calls(), ["Scan 0"]);
}

#[tokio::test]
async fn a_failed_scan_request_does_not_mean_that_wifi_is_off() {
    let expected = |error: &str| {
        [
            "scanning: true".into(),
            format!(
                "WifiScan: Wi-Fi scan request failed: backend operation failed: {error}: No such device"
            ),
            "1 networks, 0 actions".into(),
            "scanning: false".into(),
        ]
    };

    let failure = expected("net.connman.iwd.Failed");
    let no_such_device = |iwd: &RunningIwd| iwd.fail("Scan", "No such device");
    iwd_reports(
        "disconnected",
        no_such_device,
        &failure.each_ref().map(|text| &**text),
    )
    .await;

    let failure = expected("org.freedesktop.DBus.Error.Failed");
    let no_such_device = |mock: &MockWpaSupplicant| mock.fail_scans("No such device");
    wpa_supplicant_reports(no_such_device, &failure.each_ref().map(|text| &**text)).await;
}

#[tokio::test]
async fn without_an_adapter_iwd_is_off_and_wpa_supplicant_fails_to_scan() {
    let private = PrivateBus::start();
    let _iwd = MockIwd::start(&private, Vec::new(), Vec::new()).await;
    listen(&private).expect(&["off"]).await;

    let private = PrivateBus::start();
    let _wpa_supplicant = MockWpaSupplicant::start(&private, Vec::new()).await;
    listen(&private)
        .expect(&[
            "scanning: true",
            "WifiScan: Wi-Fi scan request failed: backend operation is not available: \
             wpa_supplicant is not managing a wireless interface",
            "0 networks, 0 actions",
            "scanning: false",
        ])
        .await;
}

#[tokio::test]
async fn any_other_error_of_iwd_is_a_failure() {
    iwd_reports(
        "disconnected",
        |iwd| iwd.fail("GetManagedObjects", "Permission denied"),
        &["Wifi: backend operation failed: net.connman.iwd.Failed: Permission denied"],
    )
    .await;
    iwd_reports(
        "disconnected",
        |iwd| iwd.fail("Scan", "Permission denied"),
        &[
            "scanning: true",
            "WifiScan: Wi-Fi scan request failed: backend operation failed: net.connman.iwd.Failed: Permission denied",
            "1 networks, 0 actions",
            "scanning: false",
        ],
    )
    .await;
}

/// For iwd only the name of an error says that it scans already.
#[tokio::test]
async fn an_error_of_iwd_with_in_progress_in_its_text_only_is_a_failure() {
    iwd_reports(
        "disconnected",
        |iwd| iwd.fail("Scan", "InProgress"),
        &[
            "scanning: true",
            "WifiScan: Wi-Fi scan request failed: backend operation failed: net.connman.iwd.Failed: InProgress",
            "1 networks, 0 actions",
            "scanning: false",
        ],
    )
    .await;
}

#[tokio::test]
async fn a_service_that_does_not_answer_ends_the_round() {
    let wifi = |service: &str| format!("Wifi: timed out: {service} did not answer");
    let scan = |service: &str| format!("WifiScan: timed out: {service} did not answer");

    let failure = wifi("iwd");
    let round = [&*failure, "scanning: false"];
    iwd_reports(
        "disconnected",
        |iwd| iwd.silence("GetManagedObjects"),
        &round,
    )
    .await;
    let round = [
        "scanning: true",
        "WifiScan works",
        &failure,
        "scanning: false",
    ];
    let no_list = |iwd: &RunningIwd| iwd.silence("GetOrderedNetworks");
    iwd_reports("disconnected", no_list, &round).await;
    let round = ["scanning: true", &scan("iwd"), "scanning: false"];
    iwd_reports("disconnected", |iwd| iwd.silence("Scan"), &round).await;

    let failure = wifi("wpa_supplicant");
    let round = [
        "scanning: true",
        "WifiScan works",
        &failure,
        "scanning: false",
    ];
    wpa_supplicant_reports(|mock| mock.silence("BSSs"), &round).await;
    let round = ["scanning: true", &scan("wpa_supplicant"), "scanning: false"];
    wpa_supplicant_reports(|mock| mock.silence("Scan"), &round).await;
}

/// iwd has just answered when it is asked for this, and wpa_supplicant has not.
#[tokio::test]
async fn not_learning_whether_a_scan_runs_ends_the_round_for_wpa_supplicant_only() {
    iwd_reports(
        "disconnected",
        |iwd| iwd.silence("Scanning"),
        &[
            "scanning: true",
            "WifiScan works",
            "1 networks, 0 actions",
            // Nothing has said that the scan is over.
            "scanning: true",
        ],
    )
    .await;
    wpa_supplicant_reports(
        |mock| mock.silence("Scanning"),
        &[
            "Wifi: timed out: wpa_supplicant did not answer",
            "scanning: false",
        ],
    )
    .await;
}

// Services that come and go

const NONE_RUNS: &str = "[Wi-Fi] neither iwd nor wpa_supplicant is running";

async fn start_iwd(private: &PrivateBus) -> RunningIwd {
    let stations = vec![station(3, vec![network("home", "psk", -4000)])];
    MockIwd::start(private, stations, Vec::new()).await
}

async fn start_wpa_supplicant(private: &PrivateBus) -> MockWpaSupplicant {
    MockWpaSupplicant::start(private, vec![(vec![HOME, HOME_5G], Vec::new())]).await
}

/// Another network, so that the lists of the two services differ in length.
const HOME_5G: Bss = Bss {
    ssid: b"home 5G",
    ..HOME
};

#[tokio::test]
async fn a_service_that_starts_after_netui_is_used_at_once() {
    let private = PrivateBus::start();
    let mut listener = listen(&private);
    listener.expect(&[NONE_RUNS]).await;
    let _iwd = start_iwd(&private).await;
    let round = ["scanning: true", "WifiScan works", "1 networks, 0 actions"];
    listener.expect(&["[Wi-Fi] using iwd"]).await;
    listener.expect(&round).await;

    let private = PrivateBus::start();
    let mut listener = listen(&private);
    listener.expect(&[NONE_RUNS]).await;
    let _wpa_supplicant = start_wpa_supplicant(&private).await;
    let round = ["scanning: true", "WifiScan works", "2 networks, 0 actions"];
    listener.expect(&["[Wi-Fi] using wpa_supplicant"]).await;
    listener.expect(&round).await;
}

#[tokio::test]
async fn a_service_that_stops_is_reported_and_used_again_when_it_is_back() {
    let private = PrivateBus::start();
    let iwd = start_iwd(&private).await;
    let mut listener = listen(&private);
    listener.until("scanning: false").await;

    iwd.stop().await;
    listener.until("left, stopped: Some(\"iwd\")").await;
    // Nothing is left to ask, so nothing is reported until it is back.
    assert!(listener.during(Duration::from_secs(3)).await.is_empty());

    let iwd = start_iwd(&private).await;
    listener.expect(&["[Wi-Fi] using iwd"]).await;
    listener.until("1 networks, 0 actions").await;

    // It stops while netui waits for an answer.
    listener.until("scanning: false").await;
    iwd.silence("GetOrderedNetworks");
    listener.actions_ended.send_replace(1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    iwd.stop().await;
    listener.until("left, stopped: Some(\"iwd\")").await;
}

#[tokio::test]
async fn iwd_is_used_whenever_it_runs_and_wpa_supplicant_otherwise() {
    let private = PrivateBus::start();
    let wpa_supplicant = start_wpa_supplicant(&private).await;
    let mut listener = listen(&private);
    listener.until("2 networks, 0 actions").await;

    let iwd = start_iwd(&private).await;
    listener.until("left, stopped: None").await;
    listener.expect(&["[Wi-Fi] using iwd"]).await;
    listener.until("1 networks, 0 actions").await;

    iwd.stop().await;
    listener.until("left, stopped: Some(\"iwd\")").await;
    listener.expect(&["[Wi-Fi] using wpa_supplicant"]).await;
    listener.until("2 networks, 0 actions").await;

    // Whether the other one runs makes no difference to iwd.
    let _iwd = start_iwd(&private).await;
    listener.until("[Wi-Fi] using iwd").await;
    listener.until("scanning: false").await;
    wpa_supplicant.stop().await;
    let _wpa_supplicant = start_wpa_supplicant(&private).await;
    let seen = listener.during(Duration::from_millis(500)).await;
    let about_services = |text: &&String| text.contains("left") || text.contains("using");
    assert_eq!(seen.iter().find(about_services), None);
}

#[tokio::test]
async fn a_stopped_iwd_is_not_started_again() {
    let private = PrivateBus::start_with_activation("net.connman.iwd");
    let iwd = start_iwd(&private).await;
    let bus = private.bus(Timeouts::default());
    let backend = detect_wifi_backend(&bus, bus.timeouts.call).await.unwrap();
    let backend = backend.expect("iwd");
    let home = backend.get_networks().await.unwrap().remove(0);
    let mut listener = listen(&private);
    listener.until("scanning: false").await;

    iwd.stop().await;
    listener.until("left, stopped: Some(\"iwd\")").await;
    // It can go between finding it and calling it.
    assert!(backend.get_networks().await.is_err());
    assert!(backend.disconnect_network(&home).await.is_err());
    let disconnect = disconnect_network(&bus, &home, &mut Cancel::never()).await;
    let error = disconnect.unwrap_err().to_string();
    assert!(
        error.contains("neither iwd nor wpa_supplicant is running"),
        "{error}"
    );
    // Longer than any interval at which netui used to ask an iwd that is off.
    listener.during(Duration::from_secs(6)).await;
    // And with none running from the start.
    listen(&private).expect(&[NONE_RUNS]).await;
    assert_eq!(private.activations(), "");

    // The bus does start it for a call to its name, or this test would prove nothing.
    let call = private.connect().await;
    let ping = Some("org.freedesktop.DBus.Peer");
    let called = call.call_method(Some("net.connman.iwd"), "/", ping, "Ping", &());
    assert!(called.await.is_err());
    assert_eq!(private.activations(), "net.connman.iwd\n");
}

// Rows of a service that netui does not use any more

async fn first_row(bus: &Bus) -> WifiNetwork {
    let backend = detect_wifi_backend(bus, bus.timeouts.call).await.unwrap();
    let backend = backend.expect("a running service");
    backend.get_networks().await.unwrap().remove(0)
}

/// Every action on `row` fails with `reason`.
async fn assert_refused(bus: &Bus, row: &WifiNetwork, reason: &str) {
    let cancel = &mut Cancel::never();
    let results = [
        initiate_connection(bus, row, "correct horse".into(), cancel).await,
        disconnect_network(bus, row, cancel).await,
        forget_network(bus, row, cancel).await,
        has_saved_namesake(bus, row).await.map(drop),
        require_connection(bus, row).await,
    ];
    let expected = format!("backend operation is not available: {reason}");
    for result in results {
        assert_eq!(result.unwrap_err().to_string(), expected);
    }
}

#[tokio::test]
async fn a_row_of_iwd_is_refused_while_only_wpa_supplicant_runs() {
    let private = PrivateBus::start();
    let stations = vec![station(3, vec![network("home", "psk", -4000).known()])];
    let iwd = MockIwd::start(&private, stations, Vec::new()).await;
    let bus = private.bus(Timeouts::default());
    let row = first_row(&bus).await;

    iwd.stop().await;
    let wpa_supplicant = start_wpa_supplicant(&private).await;

    let reason = "this network was listed by iwd, but netui uses wpa_supplicant now";
    assert_refused(&bus, &row, reason).await;
    assert!(wpa_supplicant.calls().is_empty());
}

#[tokio::test]
async fn a_row_of_wpa_supplicant_is_refused_once_iwd_runs() {
    let private = PrivateBus::start();
    let _wpa_supplicant = start_wpa_supplicant(&private).await;
    let bus = private.bus(Timeouts::default());
    let row = first_row(&bus).await;

    let iwd = start_iwd(&private).await;

    let reason = "this network was listed by wpa_supplicant, but netui uses iwd now";
    assert_refused(&bus, &row, reason).await;
    assert!(iwd.calls().is_empty());
}

#[tokio::test]
async fn a_lost_bus_is_reported_and_the_next_one_used() {
    let silent = SilentBus::start();
    let first = PrivateBus::start();
    silent.becomes(&first);
    let _iwd = start_iwd(&first).await;
    let mut listener = Listener::start(silent.bus(Timeouts::default()));
    listener.until("scanning: false").await;

    let second = PrivateBus::start();
    silent.becomes(&second);
    drop(first);
    listener
        .until("Wifi: backend operation failed: the connection to the system bus was lost")
        .await;
    listener
        .expect(&[
            "scanning: false",
            "left, stopped: None",
            "Wifi works",
            NONE_RUNS,
        ])
        .await;
}

// Changes that must not be missed (B8)

/// Well inside every interval at which the listener reads the list without a signal.
const AT_ONCE: Duration = Duration::from_secs(2);

#[tokio::test]
async fn an_adapter_is_noticed_as_soon_as_it_comes_or_goes() {
    let private = PrivateBus::start();
    let iwd = MockIwd::start(&private, Vec::new(), Vec::new()).await;
    let mut listener = listen(&private);
    listener.expect(&["off"]).await;

    let started = Instant::now();
    iwd.plug_in(station(3, vec![network("home", "psk", -4000)]))
        .await;
    listener.until("1 networks, 0 actions").await;
    // The end of its scan, after which nothing is due for 30 seconds.
    listener.during(Duration::from_millis(500)).await;
    iwd.plug_in(station(4, vec![network("work", "psk", -4000)]))
        .await;
    listener.until("2 networks, 0 actions").await;
    listener.during(Duration::from_millis(500)).await;
    iwd.unplug(3).await;
    listener.until("1 networks, 0 actions").await;
    listener.during(Duration::from_millis(500)).await;
    iwd.unplug(4).await;
    listener.until("off").await;
    assert!(started.elapsed() < Duration::from_millis(1500) + AT_ONCE);
}

#[tokio::test]
async fn an_adapter_that_was_plugged_in_later_is_followed_too() {
    let private = PrivateBus::start();
    let iwd = start_iwd(&private).await;
    let mut listener = listen(&private);
    listener.until("scanning: false").await;
    iwd.plug_in(station(4, vec![network("work", "psk", -4000)]))
        .await;
    listener.until("2 networks, 0 actions").await;
    listener.during(Duration::from_millis(500)).await;

    let started = Instant::now();
    iwd.discover(4, network("cafe", "open", -4000)).await;
    // iwd announces every network by itself while it scans. netui waits for the end of the scan.
    assert_eq!(listener.during(Duration::from_millis(500)).await.len(), 0);
    iwd.set_station_state(4, "disconnected").await;
    listener.until("3 networks, 0 actions").await;
    assert!(started.elapsed() < AT_ONCE);
}

/// More signals than zbus keeps for one rule (64), while netui waits for an answer on the same
/// connection. They must neither hold up that answer nor get lost, and lead to one more round,
/// not to one each.
#[tokio::test]
async fn changes_while_the_list_is_read_lead_to_one_more_round() {
    let private = PrivateBus::start();
    let iwd = start_iwd(&private).await;
    let mut listener = Listener::start(private.bus(Timeouts::default()));
    listener.until("scanning: false").await;
    listener.during(Duration::from_millis(500)).await;

    // iwd puts the list together at once, and sends it later.
    iwd.delay("GetOrderedNetworks", Duration::from_secs(1));
    iwd.set_station_state(3, "disconnected").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    iwd.discover(3, network("cafe", "open", -4000)).await;
    for _ in 0..200 {
        iwd.set_station_state(3, "disconnected").await;
    }

    let seen = listener.during(Duration::from_secs(4)).await;
    let mut lists = seen.iter().filter(|text| text.contains("networks"));
    assert_eq!(lists.next().unwrap(), "1 networks, 0 actions", "{seen:?}");
    assert_eq!(
        lists.next_back().unwrap(),
        "2 networks, 0 actions",
        "{seen:?}"
    );
    assert!(lists.count() <= 1, "{seen:?}");
    assert!(
        !seen.iter().any(|text| text.contains("timed out")),
        "{seen:?}"
    );
}
