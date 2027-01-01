//! Profile validation and session storage.

use std::net::Ipv4Addr;

use crossterm::event::KeyCode;
use netui_helper::{DnsServers, Profile};

use super::{Harness, connected, ethernet, known, secured};
use crate::{
    backend::DnsOverTlsMode,
    event::{BackendEvent, Effect},
    model::{ConfigTarget, Ipv4Method, WantedProfile, WifiConfig, WifiNetwork},
};

fn static_config(ip_address: &str, gateway: &str) -> WifiConfig {
    WifiConfig {
        ipv4_method: Ipv4Method::Static,
        ip_address: ip_address.into(),
        gateway: gateway.into(),
        ..WifiConfig::default()
    }
}

fn validation_error(config: &WifiConfig) -> String {
    config
        .validate()
        .expect_err("an invalid profile")
        .to_string()
}

#[test]
fn dhcp_ignores_the_static_fields() {
    let config = WifiConfig {
        ip_address: "not an address".into(),
        gateway: "not a gateway".into(),
        ..WifiConfig::default()
    };

    assert!(config.validate().is_ok());
}

#[test]
fn each_static_field_has_its_own_error() {
    for (ip_address, gateway, expected) in [
        (
            "192.0.2.10",
            "192.0.2.1",
            "IP address must include a CIDR prefix, for example 192.0.2.10/24",
        ),
        ("x/24", "192.0.2.1", "IP address must be valid IPv4"),
        (
            "2001:db8::1/64",
            "192.0.2.1",
            "IP address must be valid IPv4",
        ),
        (
            "192.0.2.10/33",
            "192.0.2.1",
            "CIDR prefix must be between 1 and 31",
        ),
        (
            "192.0.2.10/",
            "192.0.2.1",
            "CIDR prefix must be between 1 and 31",
        ),
        ("192.0.2.10/24", "", "Gateway must be valid IPv4"),
    ] {
        assert_eq!(
            validation_error(&static_config(ip_address, gateway)),
            expected,
            "{ip_address:?} {gateway:?}"
        );
    }
}

#[test]
fn values_that_the_helper_would_refuse_are_refused_in_the_editor() {
    for (ip_address, gateway, expected) in [
        (
            "192.0.2.10/0",
            "192.0.2.1",
            "CIDR prefix must be between 1 and 31",
        ),
        (
            "192.0.2.10/32",
            "192.0.2.1",
            "CIDR prefix must be between 1 and 31",
        ),
        (
            "192.0.2.0/24",
            "192.0.2.1",
            "IP address 192.0.2.0 cannot be used: it is the first or last address of the subnet",
        ),
        (
            "192.0.2.10/24",
            "192.0.3.1",
            "Gateway 192.0.3.1 cannot be used: it is outside the subnet of the IP address",
        ),
    ] {
        assert_eq!(
            validation_error(&static_config(ip_address, gateway)),
            expected,
            "{ip_address:?} {gateway:?}"
        );
    }

    let too_many = WifiConfig {
        dns_servers: ["9.9.9.9"; 9].join(","),
        ..WifiConfig::default()
    };
    assert_eq!(
        validation_error(&too_many),
        "At most 8 DNS servers are allowed"
    );
}

#[test]
fn an_interface_that_networkd_cannot_match_by_name_gets_no_profile() {
    let mut harness = Harness::new();
    harness.interfaces(vec![ethernet("123")]);
    harness.press(KeyCode::Tab);

    harness.press(KeyCode::Char('e'));

    assert!(!harness.app.is_editing_config());
    assert!(harness.app.status_is_error());
    assert_eq!(
        harness.app.status_message(),
        "Error: Interface name \"123\" cannot have a profile: \
         systemd-networkd does not accept a number as a name"
    );
}

#[test]
fn dns_servers_are_a_comma_separated_ipv4_list() {
    let with_dns = |dns_servers: &str| WifiConfig {
        dns_servers: dns_servers.into(),
        ..WifiConfig::default()
    };

    assert_eq!(
        with_dns(" 1.1.1.1 ,, 9.9.9.9, ").dns_server_list().unwrap(),
        [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)]
    );
    assert!(with_dns("").dns_server_list().unwrap().is_empty());
    for invalid in ["1.1.1.1 9.9.9.9", "2606:4700:4700::1111", "1.1.1.1;"] {
        assert!(with_dns(invalid).validate().is_err(), "{invalid:?}");
    }
}

#[test]
fn dot_modes_map_to_the_resolved_values() {
    assert_eq!(DnsOverTlsMode::Default.resolved_mode(), "");
    assert_eq!(DnsOverTlsMode::Off.resolved_mode(), "no");
    assert_eq!(DnsOverTlsMode::Strict.resolved_mode(), "yes");
}

#[test]
fn saving_trims_the_text_fields() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Right);
    harness.press(KeyCode::Down);
    harness.type_text(" 192.0.2.10/24 ");
    harness.press(KeyCode::Down);
    harness.type_text(" 192.0.2.1 ");
    harness.press(KeyCode::Down);
    harness.type_text(" 1.1.1.1 ");

    harness.press(KeyCode::Enter);

    assert_eq!(
        harness.app.wifi_config(&secured("home", 80)),
        WifiConfig {
            dns_servers: "1.1.1.1".into(),
            ..static_config("192.0.2.10/24", "192.0.2.1")
        }
    );
}

#[test]
fn switching_back_to_dhcp_keeps_the_typed_static_values() {
    let mut harness = Harness::with_networks(vec![secured("home", 80)]);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Right);
    harness.press(KeyCode::Down);
    harness.type_text("junk");
    harness.press(KeyCode::Up);
    harness.press(KeyCode::Right);

    harness.press(KeyCode::Enter);

    let config = harness.app.wifi_config(&secured("home", 80));
    assert_eq!(config.ipv4_method, Ipv4Method::Dhcp);
    assert_eq!(config.ip_address, "junk");
}

/// The effect of saving 1.1.1.1 as the DNS server, for a link without a kept profile.
fn apply(target: ConfigTarget, connected: Option<WifiNetwork>) -> Effect {
    Effect::Apply(WantedProfile {
        target,
        profile: Profile {
            dns_servers: DnsServers::new(vec!["1.1.1.1".parse().unwrap()]).unwrap(),
            ..Profile::default()
        },
        connected,
        kept: None,
        is_changed: true,
        is_uncertain: false,
        may_replace: false,
        is_chosen: true,
        elsewhere: None,
    })
}

#[test]
fn an_ethernet_profile_is_applied_at_once_and_not_shown_before_it_is_kept() {
    let mut harness = Harness::new();
    harness.interfaces(vec![ethernet("eth0")]);
    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text("1.1.1.1");
    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.status_message(),
        "Applying the profile of eth0..."
    );
    let target = ConfigTarget::Ethernet {
        interface: "eth0".into(),
    };
    assert_eq!(harness.effects, [apply(target, None)]);
    // One at a time.
    harness.press(KeyCode::Char('e'));
    assert_eq!(harness.app.status_message(), "Please wait...");
    assert!(!harness.app.is_editing_config());

    // netui does not say that it was kept.
    harness.apply(BackendEvent::ActionCompleted(Err("not applied".into())));
    harness.press(KeyCode::Char('e'));

    assert!(harness.app.is_editing_config());
    assert_eq!(harness.app.edit_config(), &WifiConfig::default());
}

/// What the list shows when the profile is saved decides, for the adapter that it was opened for.
#[test]
fn only_the_profile_of_the_connected_network_is_applied_at_once() {
    let mut on_another_adapter = connected("home", 80);
    on_another_adapter.objects.interface = "wlan1".into();
    for (networks, is_applied) in [
        (vec![connected("home", 80)], true),
        (vec![known("home", 80)], false),
        (vec![known("home", 80), connected("cafe", 80)], false),
        (vec![on_another_adapter], false),
        (Vec::new(), false),
    ] {
        let mut harness = Harness::with_networks(vec![connected("home", 80)]);
        harness.press(KeyCode::Char('e'));
        harness.press(KeyCode::Down);
        harness.type_text("1.1.1.1");

        harness.networks(networks);
        harness.press(KeyCode::Enter);

        let (status, shown) = if is_applied {
            ("Applying the profile of home...", "")
        } else {
            (
                "Profile saved, not in use until you connect again",
                "1.1.1.1",
            )
        };
        assert_eq!(harness.app.status_message(), status);
        let target = ConfigTarget::Wifi {
            interface: "wlan0".into(),
            ssid: "home".into(),
        };
        let applied = is_applied.then(|| apply(target, Some(connected("home", 80))));
        assert_eq!(harness.effects, Vec::from_iter(applied));
        let config = harness.app.wifi_config(&known("home", 80));
        assert_eq!(config.dns_servers, shown);
    }
}

#[test]
fn wifi_and_ethernet_profiles_with_one_name_stay_separate() {
    let mut harness = Harness::with_networks(vec![secured("eth0", 80)]);
    harness.interfaces(vec![ethernet("eth0")]);
    harness.press(KeyCode::Up);
    harness.press(KeyCode::Char('e'));
    harness.press(KeyCode::Down);
    harness.type_text("1.1.1.1");
    harness.press(KeyCode::Enter);

    assert_eq!(
        harness.app.wifi_config(&secured("eth0", 80)),
        WifiConfig::default()
    );
}
