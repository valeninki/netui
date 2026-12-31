//! `WpaSupplicantBackend` against the mock on a private bus: list and forget. Connecting
//! and disconnecting are not implemented in netui.

use super::list_networks;
use super::mock_bus::{
    PrivateBus,
    wpa_supplicant::{Bss, MockWpaSupplicant, profile_path},
};
use crate::{
    app::{App, InputMode, SelectedNetworkAction},
    backend::{WifiBackend, bus::Bus, wpa_supplicant::WpaSupplicantBackend},
    model::{WifiNetwork, WifiSecurity},
};

type Interfaces = Vec<(Vec<Bss>, Vec<(&'static str, &'static str)>)>;

/// The bus is returned first so that it is dropped last.
async fn start(interfaces: Interfaces) -> (PrivateBus, MockWpaSupplicant, WpaSupplicantBackend) {
    let bus = PrivateBus::start();
    let mock = MockWpaSupplicant::start(&bus, interfaces).await;
    let backend = WpaSupplicantBackend::new(bus.connect().await, mock.owner());
    (bus, mock, backend)
}

fn bss(ssid: &'static [u8], signal: i16, key_mgmt: &'static [&'static str]) -> Bss {
    Bss {
        ssid,
        signal,
        key_mgmt,
    }
}

async fn row(backend: &WpaSupplicantBackend, ssid: &str, security: WifiSecurity) -> WifiNetwork {
    let rows = backend.get_networks().await.unwrap();
    rows.into_iter()
        .find(|row| row.ssid == ssid && row.security == security)
        .expect("a row with that name and security type")
}

fn removed(interface: u32, number: u32) -> [String; 2] {
    [
        format!("RemoveNetwork {}", profile_path(interface, number)),
        format!("SaveConfig {interface}"),
    ]
}

#[tokio::test]
async fn lists_one_row_per_name_and_security_type() {
    let (_bus, _mock, backend) = start(vec![(
        vec![
            bss(b"Cafe", -40, &[]),
            bss(b"Cafe", -70, &["wpa-psk"]),
            // A second access point of the same network, with a newer standard.
            bss(b"Cafe", -64, &["wpa-psk", "sae"]),
            bss(b"Cafe", -76, &["wpa-eap"]),
        ],
        vec![("\"Cafe\"", "WPA-PSK")],
    )])
    .await;

    let rows: Vec<_> = backend
        .get_networks()
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.security, row.signal_strength, row.is_known()))
        .collect();

    assert_eq!(
        rows,
        [
            (WifiSecurity::Open, 100, false),
            (WifiSecurity::WpaPersonal, 60, true),
            (WifiSecurity::WpaEnterprise, 40, false),
        ]
    );
}

#[tokio::test]
async fn forgets_the_profile_of_the_chosen_row_only() {
    let (_bus, mock, backend) = start(vec![(
        vec![bss(b"Cafe", -40, &[]), bss(b"Cafe", -60, &["wpa-psk"])],
        vec![("\"Cafe\"", "NONE"), ("\"Cafe\"", "WPA-PSK")],
    )])
    .await;

    let secured = row(&backend, "Cafe", WifiSecurity::WpaPersonal).await;
    backend.forget_network(&secured).await.unwrap();

    assert_eq!(mock.calls(), removed(0, 1));
}

#[tokio::test]
async fn an_unsaved_row_never_forgets_a_profile_with_the_same_name() {
    let (_bus, mock, backend) = start(vec![(
        vec![bss(b"Cafe", -40, &[])],
        vec![("\"Cafe\"", "WPA-PSK")],
    )])
    .await;

    let open = row(&backend, "Cafe", WifiSecurity::Open).await;

    assert!(!open.is_known());
    let error = backend.forget_network(&open).await.unwrap_err().to_string();
    assert!(error.contains("no saved profile"), "{error}");
    assert!(mock.calls().is_empty());
}

#[tokio::test]
async fn forgets_on_the_interface_that_has_the_profile() {
    let home = || bss(b"home", -60, &["wpa-psk"]);
    let (_bus, mock, backend) = start(vec![
        (vec![bss(b"home", -40, &["wpa-psk"])], vec![]),
        (
            vec![home()],
            vec![("\"other\"", "SAE"), ("\"home\"", "SAE")],
        ),
    ])
    .await;

    let home = row(&backend, "home", WifiSecurity::WpaPersonal).await;
    assert_eq!(home.objects.interface, "wlan1");
    backend.forget_network(&home).await.unwrap();

    assert_eq!(mock.calls(), removed(1, 1));
}

#[tokio::test]
async fn a_reused_profile_number_does_not_forget_another_network() {
    let (_bus, mock, backend) = start(vec![(
        vec![bss(b"home", -40, &["wpa-psk"])],
        vec![("\"home\"", "WPA-PSK")],
    )])
    .await;
    let home = row(&backend, "home", WifiSecurity::WpaPersonal).await;

    // Another program removes "home" and adds "work", which gets the free number.
    mock.save(0, 0, ("\"work\"", "WPA-PSK")).await;

    assert!(backend.forget_network(&home).await.is_err());
    assert!(mock.calls().is_empty());
}

#[tokio::test]
async fn a_reused_profile_number_does_not_forget_a_name_that_only_looks_the_same() {
    let (_bus, mock, backend) = start(vec![(
        vec![bss(b"x\xfe", -40, &["wpa-psk"])],
        vec![("78fe", "WPA-PSK")],
    )])
    .await;
    let [row] = backend.get_networks().await.unwrap().try_into().unwrap();

    mock.save(0, 0, ("78ff", "WPA-PSK")).await;

    assert!(backend.forget_network(&row).await.is_err());
    assert!(mock.calls().is_empty());
}

#[tokio::test]
async fn a_confirmation_survives_a_refresh_only_while_its_profile_exists() {
    let (_bus, mock, backend) = start(vec![(
        vec![bss(b"home", -40, &["wpa-psk"])],
        vec![("\"home\"", "WPA-PSK")],
    )])
    .await;
    let home = row(&backend, "home", WifiSecurity::WpaPersonal).await;
    let mut app = App::new(Bus::default());
    let refresh = async |app: &mut App| {
        let rows = backend.get_networks().await.unwrap();
        list_networks(app, rows);
    };
    refresh(&mut app).await;

    app.forget_selected_network();
    refresh(&mut app).await;
    assert_eq!(
        app.submit_confirmation(),
        Some(SelectedNetworkAction::Forget { network: home })
    );

    app.forget_selected_network();
    mock.save(0, 0, ("\"work\"", "WPA-PSK")).await;
    refresh(&mut app).await;
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert_eq!(app.submit_confirmation(), None);
}

/// Also those that need no password. The service is asked for nothing.
#[tokio::test]
async fn connecting_is_refused_before_a_password_is_typed() {
    for (key_mgmt, saved) in [
        (&[][..], vec![]),
        (&["wpa-psk"], vec![]),
        (&["wpa-psk"], vec![("\"home\"", "WPA-PSK")]),
        (&["wpa-eap"], vec![]),
    ] {
        let (_bus, mock, backend) = start(vec![(vec![bss(b"home", -40, key_mgmt)], saved)]).await;
        let mut app = App::new(Bus::default());
        list_networks(&mut app, backend.get_networks().await.unwrap());

        assert_eq!(app.toggle_selected_network(), None);

        assert_eq!(app.input_mode(), &InputMode::Normal);
        let shown = "Not supported: connecting through wpa_supplicant. netui needs iwd for that";
        assert_eq!(app.status_message(), shown);
        assert!(mock.calls().is_empty());
    }
}

#[tokio::test]
async fn whatever_needs_iwd_says_so() {
    let (_bus, mock, backend) = start(vec![(vec![bss(b"home", -40, &["wpa-psk"])], vec![])]).await;
    let home = row(&backend, "home", WifiSecurity::WpaPersonal).await;

    for sets_ip in [false, true] {
        let support = backend.require_profile_support(sets_ip).await;
        let shown = "wpa_supplicant connection requests are not implemented yet";
        assert!(support.unwrap_err().to_string().ends_with(shown));
    }
    let connection = backend.require_connection(&home).await;
    let shown = "netui needs iwd for the profiles of networks, and this one is connected through \
                 wpa_supplicant";
    assert!(connection.unwrap_err().to_string().ends_with(shown));
    let ssid = backend.connected_ssid("wlan0").await;
    assert!(
        ssid.unwrap_err()
            .to_string()
            .ends_with("iwd is not running")
    );
    assert_eq!(backend.adapter("wlan0").await.unwrap(), None);
    assert!(mock.calls().is_empty());
}

#[tokio::test]
async fn matches_names_by_their_bytes() {
    let (_bus, mock, backend) = start(vec![(
        vec![
            bss("café".as_bytes(), -40, &["wpa-psk"]),
            // The digits wpa_supplicant writes for "café", as a name of its own.
            bss(b"636166c3a9", -40, &["wpa-psk"]),
            // Not UTF-8. Both are shown as "x\u{fffd}".
            bss(b"x\xfe", -40, &["wpa-psk"]),
            bss(b"x\xff", -40, &["wpa-psk"]),
        ],
        vec![("636166c3a9", "WPA-PSK"), ("78ff", "WPA-PSK")],
    )])
    .await;

    let rows = backend.get_networks().await.unwrap();
    let known: Vec<_> = rows
        .iter()
        .map(|row| (row.ssid.as_str(), row.is_known()))
        .collect();
    assert_eq!(
        known,
        [
            ("636166c3a9", false),
            ("café", true),
            ("x\u{fffd}", false),
            ("x\u{fffd}", true),
        ]
    );

    backend.forget_network(&rows[3]).await.unwrap();
    assert_eq!(mock.calls(), removed(0, 1));
}
