//! What the listener of each Wi-Fi backend reports, event by event, against the mocks on a private
//! bus. The two backends share one loop, so this also pins where they differ.

use std::time::Duration;

use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use super::mock_bus::{
    PrivateBus,
    iwd::{MockIwd, RunningIwd, network, station},
    wait_for_event,
    wpa_supplicant::{Bss, MockWpaSupplicant},
};
use crate::{
    app::{BACKEND_EVENT_CHANNEL_CAPACITY, BackendEvent},
    backend::{
        ActiveWifiBackend,
        bus::{Bus, Timeouts},
        iwd::IwdBackend,
        wpa_supplicant::WpaSupplicantBackend,
    },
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
    fn start(backend: ActiveWifiBackend) -> Self {
        let (sender, events) = mpsc::channel(BACKEND_EVENT_CHANNEL_CAPACITY);
        let actions_ended = watch::Sender::new(0);
        let task = backend.spawn_listener(sender, actions_ended.subscribe());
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
}

fn text(event: BackendEvent) -> String {
    match event {
        BackendEvent::WifiScanStateChanged(scanning) => format!("scanning: {scanning}"),
        BackendEvent::WifiTurnedOff => "off".into(),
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
async fn bus(private: &PrivateBus) -> (Bus, zbus::Connection) {
    let bus = private.bus(Timeouts {
        call: Duration::from_millis(500),
        ..Timeouts::default()
    });
    let connection = bus.connect(bus.timeouts.call).await.unwrap();
    (bus, connection)
}

async fn listen_to_iwd(private: &PrivateBus) -> Listener {
    let (bus, connection) = bus(private).await;
    let backend = IwdBackend::from_connection(connection, bus.timeouts);
    Listener::start(ActiveWifiBackend::Iwd(backend))
}

async fn listen_to_wpa_supplicant(private: &PrivateBus) -> Listener {
    let (_, connection) = bus(private).await;
    let backend = WpaSupplicantBackend::from_connection(connection);
    Listener::start(ActiveWifiBackend::WpaSupplicant(backend))
}

/// One station that sees one network, and what the listener reports after `prepare`.
async fn iwd_reports(state: &'static str, prepare: impl FnOnce(&RunningIwd), expected: &[&str]) {
    let private = PrivateBus::start();
    let stations = vec![station(3, vec![network("home", "psk", -4000)]).state(state)];
    let iwd = MockIwd::start(&private, stations, Vec::new()).await;
    prepare(&iwd);
    listen_to_iwd(&private).await.expect(expected).await;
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
    let mut listener = listen_to_wpa_supplicant(&private).await;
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
    let mut listener = listen_to_wpa_supplicant(&private).await;
    listener
        .expect(&[
            "scanning: true",
            "WifiScan works",
            "1 networks, 0 actions",
            "scanning: false",
        ])
        .await;

    // Well inside the 30 second poll, and the next scan request is not due yet.
    let list = |event| Some(text(event)).filter(|text| text.contains("networks"));
    let announce = async || mock.announce_scan(0).await;
    let listed = wait_for_event(&mut listener.events, list, announce).await;
    assert_eq!(listed, "1 networks, 0 actions");

    listener.actions_ended.send_replace(1);
    let after_action = |event| list(event).filter(|text| text.contains("1 actions"));
    wait_for_event(&mut listener.events, after_action, async || {}).await;
    assert_eq!(mock.calls(), ["Scan 0"]);
}

#[tokio::test]
async fn only_iwd_reports_that_wifi_is_off() {
    iwd_reports("off", |_| {}, &["off"]).await;
    let no_such_device = |iwd: &RunningIwd| iwd.fail("Scan", "No such device");
    iwd_reports("disconnected", no_such_device, &["scanning: true", "off"]).await;

    wpa_supplicant_reports(
        |mock| mock.fail_scans("No such device"),
        &[
            "scanning: true",
            "WifiScan: Wi-Fi scan request failed: backend operation failed: org.freedesktop.DBus.Error.Failed: No such device",
            "1 networks, 0 actions",
            "scanning: false",
        ],
    )
    .await;
}

#[tokio::test]
async fn without_an_adapter_iwd_is_off_and_wpa_supplicant_fails_to_scan() {
    let private = PrivateBus::start();
    let _iwd = MockIwd::start(&private, Vec::new(), Vec::new()).await;
    listen_to_iwd(&private).await.expect(&["off"]).await;

    let _wpa_supplicant = MockWpaSupplicant::start(&private, Vec::new()).await;
    listen_to_wpa_supplicant(&private)
        .await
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
async fn a_service_that_is_not_running_counts_as_off_for_iwd_only() {
    let private = PrivateBus::start();
    listen_to_iwd(&private).await.expect(&["off"]).await;

    let mut listener = listen_to_wpa_supplicant(&private).await;
    listener.expect(&["scanning: true"]).await;
    let mut failures = Vec::new();
    for _ in 0..2 {
        let next = wait_for_event(&mut listener.events, |event| Some(text(event)), async || {});
        failures.push(next.await);
    }
    assert!(failures[0].starts_with("WifiScan: Wi-Fi scan request failed: "));
    assert!(failures[1].starts_with("Wifi: "));
    listener.expect(&["scanning: false", &failures[1]]).await;
}

#[tokio::test]
async fn any_other_error_of_iwd_is_a_failure() {
    iwd_reports(
        "disconnected",
        |iwd| iwd.fail("State", "Permission denied"),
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

#[tokio::test]
async fn a_service_that_does_not_answer_ends_the_round() {
    let wifi = |service: &str| format!("Wifi: timed out: {service} did not answer");
    let scan = |service: &str| format!("WifiScan: timed out: {service} did not answer");

    let failure = wifi("iwd");
    let round = [&*failure, "scanning: false"];
    iwd_reports("disconnected", |iwd| iwd.silence("Introspect"), &round).await;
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
