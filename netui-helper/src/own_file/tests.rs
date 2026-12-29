use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use proptest::{collection::vec, prelude::*};

use super::{Error, for_each_setting};
use crate::{
    DnsOverTlsMode, DnsServers, InterfaceName, Link, Profile, Ssid, StaticAddress,
    file::{Base, Dhcp},
    networkd::load_match,
    store::OwnFile,
    strategies::{config, text},
    test_directories::TestDirectories,
};

const WIFI: &str = "etc/20-wifi.network";
const HOME: &str = "run/00-netui-wifi-486f6d65-wlan0.network";

fn wifi(ssid: &str) -> Link {
    Link::Wifi {
        interface: InterfaceName::new("wlan0").unwrap(),
        ssid: Ssid::new(ssid.as_bytes()).unwrap(),
    }
}

/// Changes DNS servers only.
fn dns() -> Profile {
    Profile {
        address: None,
        dns_servers: DnsServers::new(vec!["9.9.9.9".parse().unwrap()]).unwrap(),
        dns_over_tls: DnsOverTlsMode::Default,
    }
}

fn address() -> Profile {
    let ip = |ip: &str| ip.parse().unwrap();
    Profile {
        address: Some(StaticAddress::new(ip("192.0.2.10"), 24, ip("192.0.2.1")).unwrap()),
        ..dns()
    }
}

/// With the user's file [`WIFI`].
fn directories(text: &str) -> TestDirectories {
    let directories = TestDirectories::new();
    directories.write(WIFI, text);
    directories
}

fn find(directories: &TestDirectories, reported: &str) -> Result<OwnFile, Error> {
    find_for(directories, &directories.path(reported), &address())
}

fn find_for(
    directories: &TestDirectories,
    reported: &Path,
    profile: &Profile,
) -> Result<OwnFile, Error> {
    let store = directories.store();
    directories.all().find(&store, reported, profile)
}

/// Puts a profile for `ssid` into use, on top of what the link uses now.
fn apply(directories: &TestDirectories, ssid: &str, reported: &str) -> OwnFile {
    let own = find(directories, reported).unwrap();
    let mut store = directories.store();
    store.apply(&wifi(ssid), &address(), &own).unwrap();
    store.keep(&wifi(ssid)).unwrap();
    own
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

#[test]
fn a_file_in_each_of_the_directories_is_found() {
    let directories = TestDirectories::new();
    for directory in ["etc", "run", "local", "usr"] {
        let name = format!("{directory}/{directory}.network");
        directories.write(&name, "[Match]\nName=wlan0\n");

        let own = find(&directories, &name).unwrap();
        assert_eq!(own.path, directories.path(&name));
        assert!(own.drop_ins.is_empty());
    }
}

#[test]
fn a_directory_behind_a_link_is_recognized() {
    let directories = TestDirectories::new();
    let real = directories.path("real");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("a.network"), "").unwrap();
    symlink(&real, directories.path("usr")).unwrap();

    // networkd reports where the directory really is. That place may not last.
    let own = find(&directories, "real/a.network").unwrap();
    assert_eq!(own.path, directories.path("usr/a.network"));
}

#[test]
fn a_file_elsewhere_is_refused() {
    let directories = directories("");
    directories.write("other/a.network", "");
    directories.write("etc/deeper/a.network", "");
    for reported in [
        "other/a.network",
        "etc/deeper/a.network",
        "etc/../other/a.network",
        "etc/..",
        "a.network",
    ] {
        let error = find(&directories, reported).unwrap_err();
        assert!(matches!(error, Error::Elsewhere(_)), "{reported}: {error}");
    }
    for reported in ["20-wifi.network", "", "/"] {
        let error = find_for(&directories, Path::new(reported), &dns()).unwrap_err();
        assert!(matches!(error, Error::Elsewhere(_)), "{reported}: {error}");
    }
}

/// It could set an address, which the profile would then not replace.
#[test]
fn a_drop_in_that_cannot_be_read_is_an_error() {
    // Neither is what its name says: a file as the directory, and a directory as a drop-in.
    for (name, unreadable) in [
        ("etc/20-wifi.network.d", "etc/20-wifi.network.d"),
        (
            "etc/20-wifi.network.d/a.conf/b",
            "etc/20-wifi.network.d/a.conf",
        ),
    ] {
        let directories = directories("");
        directories.write(name, "");
        match find(&directories, WIFI).unwrap_err() {
            Error::Unreadable { path, .. } => assert_eq!(path, directories.path(unreadable)),
            error => panic!("{error}"),
        }
    }
}

#[test]
fn a_file_that_is_gone_is_an_error() {
    let directories = TestDirectories::new();
    let error = find(&directories, WIFI).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Cannot read {}: No such file or directory (os error 2)",
            directories.path(WIFI).display()
        )
    );
}

// ---------------------------------------------------------------------------
// The file behind a profile
// ---------------------------------------------------------------------------

#[test]
fn the_file_behind_a_profile_in_use_is_found() {
    let directories = directories("[Network]\nDHCP=yes\n[DHCPv4]\nRouteMetric=1025\n");
    directories.write("etc/20-wifi.network.d/privacy.conf", "");
    let first = apply(&directories, "Home", WIFI);

    // networkd now reports netui's file, for the same network and while choosing another.
    let again = find(&directories, HOME).unwrap();
    assert_eq!(again, first);
    assert_eq!(again.path, directories.path(WIFI));
    // From the user's file. The profile itself says `DHCP=ipv6`.
    assert_eq!(
        again.base,
        Base {
            dhcp: Dhcp::Yes,
            route_metric: Some(1025)
        }
    );

    for ssid in ["Home", "Cafe", "Home"] {
        assert_eq!(apply(&directories, ssid, HOME), first, "{ssid}");
    }
    let base = fs::read_link(directories.path(&format!("{HOME}.d/base"))).unwrap();
    assert_eq!(base, directories.path(WIFI));
    assert_eq!(
        directories.names(&format!("{HOME}.d")),
        ["10-privacy.conf", "99-netui.conf", "base"]
    );
}

#[test]
fn drop_ins_behind_a_profile_are_looked_up_again() {
    let directories = directories("");
    directories.write("etc/20-wifi.network.d/old.conf", "");
    apply(&directories, "Home", WIFI);

    fs::remove_file(directories.path("etc/20-wifi.network.d/old.conf")).unwrap();
    directories.write("run/20-wifi.network.d/new.conf", "");
    let own = find(&directories, HOME).unwrap();
    assert_eq!(
        own.drop_ins,
        [directories.path("run/20-wifi.network.d/new.conf")]
    );
}

#[test]
fn a_profile_that_leads_nowhere_useful_is_refused() {
    let base = format!("{HOME}.d/base");
    type Target = fn(&TestDirectories) -> PathBuf;
    let cases: [(&str, Target); 4] = [
        ("itself", |directories| directories.path(HOME)),
        ("another profile", |directories| {
            directories.path("run/00-netui-wifi-43616665-wlan0.network")
        }),
        ("elsewhere", |directories| {
            directories.write("other/20-wifi.network", "");
            directories.path("other/20-wifi.network")
        }),
        ("nowhere", |directories| {
            directories.path("etc/gone.network")
        }),
    ];
    for (name, target) in cases {
        let directories = directories("");
        apply(&directories, "Home", WIFI);
        apply(&directories, "Cafe", WIFI);
        fs::remove_file(directories.path(&base)).unwrap();
        symlink(target(&directories), directories.path(&base)).unwrap();

        let error = find(&directories, HOME).unwrap_err();
        let is_expected = match name {
            "elsewhere" => matches!(error, Error::Elsewhere(_)),
            "nowhere" => matches!(error, Error::Unreadable { .. }),
            _ => matches!(error, Error::BasedOnNetui(_)),
        };
        assert!(is_expected, "{name}: {error}");
    }
}

#[test]
fn a_profile_that_was_removed_by_hand_is_an_error() {
    let directories = directories("");
    apply(&directories, "Home", WIFI);
    fs::remove_file(directories.path(HOME)).unwrap();
    fs::remove_dir_all(directories.path(&format!("{HOME}.d"))).unwrap();

    assert_eq!(
        find(&directories, HOME).unwrap_err().to_string(),
        "00-netui-wifi-486f6d65-wlan0.network cannot be used: \
         it was removed. Run \"networkctl reload\""
    );
}

/// Only names that netui itself uses, in its own directory, are netui's.
#[test]
fn files_that_only_look_like_netui_belong_to_the_user() {
    let directories = TestDirectories::new();
    for name in [
        "run/00-netui-.network",
        "run/00-netui-lan.network",
        "run/00-netui-ether-all.network",
        "etc/00-netui-wifi-486f6d65-wlan0.network",
    ] {
        directories.write(name, "");
        let own = find(&directories, name).unwrap();
        assert_eq!(own.path, directories.path(name));
    }
}

// ---------------------------------------------------------------------------
// Drop-ins
// ---------------------------------------------------------------------------

#[test]
fn drop_ins_are_those_that_networkd_reads() {
    let directories = directories("");
    for name in [
        // The first directory wins, and the order is that of the names.
        "etc/20-wifi.network.d/b.conf",
        "run/20-wifi.network.d/b.conf",
        "run/20-wifi.network.d/a.conf",
        "local/20-wifi.network.d/c.conf",
        "usr/20-wifi.network.d/c.conf",
        "usr/20-wifi.network.d/B.conf",
        // Not read by networkd.
        "etc/20-wifi.network.d/.hidden.conf",
        "etc/20-wifi.network.d/a.conf~",
        "etc/20-wifi.network.d/a.conf.bak",
        "etc/20-wifi.network.d/README",
        // Those of other files.
        "etc/20-wifi.d/x.conf",
        "etc/20-.network.d/x.conf",
        "etc/network.d/x.conf",
    ] {
        directories.write(name, "");
    }

    let own = find(&directories, WIFI).unwrap();
    let expected = [
        "usr/20-wifi.network.d/B.conf",
        "run/20-wifi.network.d/a.conf",
        "etc/20-wifi.network.d/b.conf",
        "local/20-wifi.network.d/c.conf",
    ];
    assert_eq!(own.drop_ins, expected.map(|name| directories.path(name)));
}

#[test]
fn drop_ins_change_what_the_file_says() {
    let directories = directories("[Network]\nDHCP=yes\n[DHCPv4]\nRouteMetric=1\n");
    directories.write("run/20-wifi.network.d/a.conf", "[Network]\nDHCP=ipv4\n");
    directories.write("etc/20-wifi.network.d/b.conf", "[DHCPv4]\nRouteMetric=2\n");
    symlink("/nowhere", directories.path("etc/20-wifi.network.d/c.conf")).unwrap();

    let expected = Base {
        dhcp: Dhcp::Ipv4,
        route_metric: Some(2),
    };
    assert_eq!(find(&directories, WIFI).unwrap().base, expected);
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

fn base(text: &str) -> Base {
    find(&directories(text), WIFI).expect(text).base
}

#[test]
fn dhcp_is_read_as_networkd_does() {
    for (value, expected) in [
        ("yes", Dhcp::Yes),
        ("True", Dhcp::Yes),
        ("1", Dhcp::Yes),
        ("both", Dhcp::Yes),
        ("ipv4", Dhcp::Ipv4),
        ("v4", Dhcp::Ipv4),
        ("ipv6", Dhcp::Ipv6),
        ("v6", Dhcp::Ipv6),
        ("no", Dhcp::No),
        ("OFF", Dhcp::No),
        ("none", Dhcp::No),
    ] {
        let text = format!("[Network]\nDHCP={value}\n");
        assert_eq!(base(&text).dhcp, expected, "{value}");
        // The last one counts.
        for before in ["yes", "no"] {
            let text = format!("[Network]\nDHCP={before}\nDHCP={value}\n");
            assert_eq!(base(&text).dhcp, expected, "{before} {value}");
        }
        // Lines that networkd does not understand are ignored.
        let text = format!("[Network]\nDHCP={value}\nDHCP=\nDHCP=IPv4\nDHCP=maybe\n");
        assert_eq!(base(&text).dhcp, expected, "{value}");
    }

    assert_eq!(base("[Match]\nDHCP=yes\n").dhcp, Dhcp::No);
    assert_eq!(base("DHCP=yes\n[Network]\n").dhcp, Dhcp::No);
}

#[test]
fn the_metric_is_read_as_networkd_does() {
    for (text, expected) in [
        ("[DHCPv4]\nRouteMetric=1025\n", Some(1025)),
        (
            "[DHCPv4]\nRouteMetric=1\n[DHCPv4]\nRouteMetric=2\n",
            Some(2),
        ),
        ("[DHCPv4]\nRouteMetric=1\nRouteMetric=x\n", Some(1)),
        ("[DHCP]\nRouteMetric=3\n", Some(3)),
        ("[DHCPv4]\nRouteMetric=1\n[DHCP]\nRouteMetric=3\n", Some(1)),
        ("[IPv6AcceptRA]\nRouteMetric=4\n", None),
        ("", None),
    ] {
        assert_eq!(base(text).route_metric, expected, "{text}");
    }
}

#[test]
fn lines_are_read_as_systemd_does() {
    for text in [
        "\u{feff}[Network]\nDHCP=ipv4",
        "  [Network]  \r\n  DHCP  =  ipv4  \r\n",
        "[Network]\n# DHCP=no\n ; DHCP=no\nDHCP=ipv4\n#DHCP=no\\\n",
        "[Network]\nDHCP= \\\nipv4\n",
        "[Network]\nDHCP= \\\n# a comment within the setting\nipv4\n",
        "[Network]\nDHCP=ipv4\nDescription=\\\nDHCP=no\n",
        "[Network]\nDescription=a\\\\\nDHCP=ipv4\n",
        "[Network]\nDHCP=\\\nipv4\\",
        "[Network]\nno setting\nDHCP=ipv4\n[Link]\nDHCP=no\n",
    ] {
        assert_eq!(base(text).dhcp, Dhcp::Ipv4, "{text:?}");
    }
}

/// A line that [`load_match`] can read as well.
///
/// Left out are the two differences that are known: `for_each_setting` takes every Unicode space
/// for one, and a header without its `]`. Only root writes these files.
fn line() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => (select_spaces(), text(8), select_spaces())
            .prop_map(|(before, value, after)| format!("{before}SSID{after}={after}{value}")),
        1 => Just("SSID=".into()),
        2 => select_spaces().prop_map(|space| format!("{space}[Match]{space}")),
        1 => Just("[Network]".into()),
        2 => text(8),
    ]
    .prop_filter("a line that is read in another way", |line| {
        let is_other_space = |c: char| c.is_whitespace() && !" \t\r".contains(c);
        let is_continued = line.trim_end().ends_with('\\');
        let is_open_header = line.trim().starts_with('[') && !line.trim().ends_with(']');
        !line.contains(is_other_space) && !is_continued && !is_open_header
    })
}

fn select_spaces() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["", " ", "\t ", "  "][..])
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_same_names_are_found_as_by_networkd(lines in vec(line(), 0..=8)) {
        let text = lines.join("\n");
        // networkd ignores a file with some characters.
        let loaded = load_match(&text);
        prop_assume!(loaded.is_some());

        // The values as they are, for the same reader of quotes and patterns.
        let mut found = String::from("[Match]\n");
        for_each_setting(&text, |section, key, value| {
            if section == "Match" && key == "SSID" {
                found += &format!("SSID={value}\n");
            }
        });

        prop_assert_eq!(load_match(&found), loaded);
    }
}

#[test]
fn a_profile_with_an_address_needs_a_file_without_one() {
    for (text, what) in [
        ("[Network]\nAddress=192.0.2.5/24\n", "an IP address"),
        ("[Address]\nAddress=192.0.2.5/24\n", "an IP address"),
        ("[Network]\nAddress=0.0.0.0/24\n", "an IP address"),
        ("[Network]\nGateway=192.0.2.1\n", "a gateway"),
        ("[Route]\nGateway=192.0.2.1\n", "a gateway"),
        ("[Route]\nGateway=_dhcp4\n", "a gateway"),
        ("[NextHop]\nGateway=192.0.2.1\n", "a gateway"),
        (
            "[Route]\nGateway=192.0.2.1\n[Network]\nGateway=\nGateway=192.0.2.2\n",
            "a gateway",
        ),
    ] {
        // It can also be in a drop-in, and the message names the right file.
        for name in [WIFI, "etc/20-wifi.network.d/address.conf"] {
            let directories = directories("");
            directories.write(name, text);
            let path = directories.path(name);
            assert_eq!(
                find(&directories, WIFI).unwrap_err().to_string(),
                format!(
                    "{} already sets {what}, so the profile can only change DNS servers and DoT",
                    path.display()
                ),
                "{text}"
            );
            assert!(find_for(&directories, &directories.path(WIFI), &dns()).is_ok());
        }
    }
}

#[test]
fn other_addresses_do_not_get_in_the_way() {
    for text in [
        "[Network]\nAddress=2001:db8::5/64\nGateway=fe80::1\n",
        "[Address]\nAddress=2001:db8::5/64\n[Route]\nGateway=_ipv6ra\n",
        "[Route]\nDestination=198.51.100.0/24\n",
        "[Neighbor]\nAddress=192.0.2.7\n",
        "[DHCPServerStaticLease]\nAddress=192.0.2.7\n",
        "[Address]\nAddress=192.0.2.5/24\n[Network]\nAddress=\n",
        "[Route]\nGateway=192.0.2.1\n[Network]\nGateway=\n",
    ] {
        base(text);
    }
}

// ---------------------------------------------------------------------------
// Files for certain networks
// ---------------------------------------------------------------------------

#[test]
fn files_for_certain_networks_are_noticed() {
    let any = "[Match]\nName=wl*\n[Network]\nDHCP=yes\n";
    let cases = [
        ("etc/20-wifi.network", "[Match]\nSSID=Home\n", true),
        (
            "usr/20-wifi.network",
            "[Match]\nBSSID=02:00:00:00:00:01\n",
            true,
        ),
        ("etc/10-any.network.d/a.conf", "[Match]\nSSID=Home\n", true),
        // Empty, or not a condition at all.
        ("etc/20-wifi.network", "[Match]\nSSID=\n", false),
        ("etc/20-wifi.network", "[Match]\n#SSID=Home\n", false),
        ("etc/20-wifi.network", "[WLAN]\nSSID=Home\n", false),
        // Not read by networkd: hidden by the file of the same name, or no `.network` file.
        ("usr/10-any.network", "[Match]\nSSID=Home\n", false),
        ("etc/20-wifi.netdev", "[Match]\nSSID=Home\n", false),
    ];

    for (name, text, expected) in cases {
        let directories = TestDirectories::new();
        directories.write("etc/10-any.network", any);
        assert!(!directories.all().depend_on_network());
        directories.write(name, text);
        assert_eq!(directories.all().depend_on_network(), expected, "{name}");
    }
}

/// They all have an `SSID=`, which says nothing about the user's files.
#[test]
fn profiles_of_netui_do_not_count_as_files_for_certain_networks() {
    let directories = directories("[Match]\nName=wlan0\n");
    apply(&directories, "Home", WIFI);
    assert!(directories.path(HOME).exists());

    assert!(!directories.all().depend_on_network());
}
