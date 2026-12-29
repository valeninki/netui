//! The text of `99-netui.conf`, the drop-in that applies a profile.
//!
//! It is read after the user's own `.network` file and its drop-ins, and changes only what
//! the profile sets.

use std::net::Ipv4Addr;

use thiserror::Error;

use crate::{DnsOverTlsMode, DnsServers, InterfaceName, Link, Profile, Ssid, StaticAddress};

/// The `DHCP=` setting of a `.network` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dhcp {
    Yes,
    Ipv4,
    Ipv6,
    No,
}

impl Dhcp {
    fn without_ipv4(self) -> Self {
        match self {
            Self::Yes | Self::Ipv6 => Self::Ipv6,
            Self::Ipv4 | Self::No => Self::No,
        }
    }

    fn value(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
            Self::No => "no",
        }
    }
}

/// What the user's own file says about the settings that a static address replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Base {
    pub dhcp: Dhcp,
    /// `RouteMetric=` in `[DHCPv4]`.
    pub route_metric: Option<u32>,
}

/// networkd's metric for routes from DHCP, if the file sets none.
const DEFAULT_ROUTE_METRIC: u32 = 1024;

/// The text that applies `profile` to `link`.
pub fn write(link: &Link, profile: &Profile, base: Base) -> String {
    // An empty value clears what the user's own file has set.
    let mut text = format!("[Match]\nName=\nName={}\n", link.interface().as_str());
    if let Link::Wifi { ssid, .. } = link {
        text += &format!("SSID=\nSSID={}\n", quote_pattern(ssid.as_str()));
    }

    let dns_servers = profile.dns_servers.as_slice();
    let mut network = String::new();
    if let Some(address) = profile.address {
        network += &format!(
            "DHCP={}\nAddress={}/{}\n",
            base.dhcp.without_ipv4().value(),
            address.address(),
            address.prefix()
        );
    }
    if !dns_servers.is_empty() {
        network += "DNS=\n";
        for server in dns_servers {
            network += &format!("DNS={server}\n");
        }
    }
    if profile.dns_over_tls != DnsOverTlsMode::Default {
        network += &format!("DNSOverTLS={}\n", profile.dns_over_tls.resolved_mode());
    }
    if !network.is_empty() {
        text += &format!("\n[Network]\n{network}");
    }

    if let Some(address) = profile.address {
        // Without the metric, a gateway on Wi-Fi would win over one on Ethernet.
        text += &format!(
            "\n[Route]\nGateway={}\nMetric={}\n",
            address.gateway(),
            base.route_metric.unwrap_or(DEFAULT_ROUTE_METRIC)
        );
    }
    if !dns_servers.is_empty() {
        // Otherwise the servers that the network announces are used as well.
        for section in ["DHCPv4", "DHCPv6", "IPv6AcceptRA"] {
            text += &format!("\n[{section}]\nUseDNS=no\nUseDNR=no\n");
        }
    }

    text
}

/// Writes `ssid` as one word that matches only itself.
///
/// networkd reads `SSID=` as a list of quoted words, and each word as a pattern. A backslash
/// protects a character from the pattern but not from the quotes, so a `"` cannot be escaped
/// inside them. The quotes are closed, it is written in single quotes, and they are opened
/// again. If it ended the word instead, networkd would drop the line and match every network,
/// or match another network that the rest of the name spells out.
fn quote_pattern(ssid: &str) -> String {
    let mut quoted = String::from("\"");
    for character in ssid.chars() {
        match character {
            '"' => quoted += QUOTE,
            '*' | '?' | '[' | ']' | '\\' | '!' => quoted.extend(['\\', character]),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// A `"` within a word in double quotes.
const QUOTE: &str = r#""'"'""#;

/// The reverse of [`quote_pattern`] for text that it has written. Anything else gives some
/// other name, which [`read`] notices.
fn unquote_pattern(quoted: &str) -> Option<String> {
    let escaped = quoted
        .strip_prefix('"')?
        .strip_suffix('"')?
        .replace(QUOTE, "\"");

    let mut ssid = String::new();
    let mut characters = escaped.chars();
    while let Some(character) = characters.next() {
        ssid.push(match character {
            '\\' => characters.next()?,
            _ => character,
        });
    }
    Some(ssid)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the file is not one that netui wrote")]
pub struct NotOurs;

/// Reads back what [`write`] has written.
///
/// Any other text is refused, even if networkd would understand it. The result therefore
/// always is the whole truth about the file.
pub fn read(text: &str) -> Result<(Link, Profile), NotOurs> {
    let (link, profile, base) = parse(text).ok_or(NotOurs)?;
    if write(&link, &profile, base) != text {
        return Err(NotOurs);
    }

    Ok((link, profile))
}

/// Picks out the values. What is missing, unknown or out of place is not reported.
fn parse(text: &str) -> Option<(Link, Profile, Base)> {
    let mut interface = None;
    let mut ssid = None;
    let mut address = None;
    let mut gateway = None;
    let mut dns_servers = Vec::new();
    let mut dns_over_tls = DnsOverTlsMode::Default;
    // These two are not written without an address, so any value will do.
    let mut base = Base {
        dhcp: Dhcp::No,
        route_metric: None,
    };

    for line in text.lines() {
        match line.split_once('=') {
            None | Some((_, "")) => {}
            Some(("Name", name)) => interface = Some(InterfaceName::new(name).ok()?),
            Some(("SSID", quoted)) => {
                ssid = Some(Ssid::new(unquote_pattern(quoted)?.as_bytes()).ok()?);
            }
            Some(("DHCP", "ipv6")) => base.dhcp = Dhcp::Ipv6,
            Some(("Address", value)) => address = Some(value.split_once('/')?),
            Some(("Gateway", value)) => gateway = Some(value.parse().ok()?),
            Some(("Metric", metric)) => base.route_metric = Some(metric.parse().ok()?),
            Some(("DNS", server)) => dns_servers.push(server.parse::<Ipv4Addr>().ok()?),
            Some(("DNSOverTLS", "no")) => dns_over_tls = DnsOverTlsMode::Off,
            Some(("DNSOverTLS", "yes")) => dns_over_tls = DnsOverTlsMode::Strict,
            Some(_) => {}
        }
    }

    let interface = interface?;
    let link = match ssid {
        Some(ssid) => Link::Wifi { interface, ssid },
        None => Link::Ethernet { interface },
    };
    let address = match (address, gateway) {
        (Some((address, prefix)), Some(gateway)) => {
            let (address, prefix) = (address.parse().ok()?, prefix.parse().ok()?);
            Some(StaticAddress::new(address, prefix, gateway).ok()?)
        }
        _ => None,
    };
    let profile = Profile {
        address,
        dns_servers: DnsServers::new(dns_servers).ok()?,
        dns_over_tls,
    };
    Some((link, profile, base))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::{Base, Dhcp, NotOurs, read, write};
    use crate::{
        DnsOverTlsMode, DnsServers, InterfaceName, Link, Profile, Ssid, StaticAddress,
        networkd::{Match, load_match},
        strategies::{base, config, edited, link, profile, ssid},
    };

    /// A name, and some that are almost the same.
    fn similar_names() -> impl Strategy<Value = (Ssid, Vec<String>)> {
        ssid().prop_flat_map(|ssid| {
            let others = prop::collection::vec(edited(ssid.as_str().into()), 8);
            (Just(ssid), others)
        })
    }

    proptest! {
        #![proptest_config(config())]

        /// networkd would apply the profile to the other network as well, or not to this one.
        #[test]
        fn a_line_matches_its_own_ssid_and_none_that_is_similar((ssid, others) in similar_names()) {
            let loaded = loaded_match(&wifi(ssid.as_str()));

            prop_assert_eq!(&loaded.names, &["wlan0"]);
            prop_assert_eq!(loaded.ssids.len(), 1);
            let names = others.iter().map(String::as_str).chain([ssid.as_str()]);
            for name in names {
                let expected = name == ssid.as_str();
                prop_assert_eq!(loaded.matches_ssid(name), expected, "{:?}", name);
                // An SSID with this in it is never in a file.
                if !name.contains('\0') {
                    let fits = crate::networkd::glibc_fits(&loaded.ssids[0], name);
                    prop_assert_eq!(fits, expected, "glibc: {:?}", name);
                }
            }
        }

        #[test]
        fn whatever_is_written_is_read_back(
            link in link(),
            profile in profile(),
            base in base(),
        ) {
            let text = write(&link, &profile, base);
            prop_assert_eq!(read(&text), Ok((link, profile)));
        }

        /// The old value would be a lie about what the file says.
        #[test]
        fn a_changed_file_is_never_read_as_the_old_one(
            (link, profile, text, changed) in (link(), profile(), base()).prop_flat_map(
                |(link, profile, base)| {
                    let text = write(&link, &profile, base);
                    (Just(link), Just(profile), Just(text.clone()), edited(text))
                },
            ),
        ) {
            // These two come from the user's file, and `read` does not tell them.
            let is_known = |line: &&str| !line.starts_with("Metric=") && !line.starts_with("DHCP=");
            let known = |text: &str| text.split('\n').filter(is_known).collect::<Vec<_>>().join("\n");
            if known(&changed) != known(&text) {
                let old = (link, profile);
                prop_assert_ne!(read(&changed), Ok(old), "{}", changed);
            }
        }
    }

    const DHCP: Base = Base {
        dhcp: Dhcp::Yes,
        route_metric: None,
    };

    fn ethernet(interface: &str) -> Link {
        Link::Ethernet {
            interface: InterfaceName::new(interface).expect(interface),
        }
    }

    fn wifi(ssid: &str) -> Link {
        Link::Wifi {
            interface: InterfaceName::new("wlan0").unwrap(),
            ssid: Ssid::new(ssid.as_bytes()).expect(ssid),
        }
    }

    /// Changes nothing.
    fn empty() -> Profile {
        Profile {
            address: None,
            dns_servers: DnsServers::default(),
            dns_over_tls: DnsOverTlsMode::Default,
        }
    }

    fn full() -> Profile {
        Profile {
            address: Some(
                StaticAddress::new(
                    "192.0.2.10".parse().unwrap(),
                    24,
                    "192.0.2.1".parse().unwrap(),
                )
                .unwrap(),
            ),
            dns_servers: DnsServers::new(vec!["9.9.9.9".parse().unwrap()]).unwrap(),
            dns_over_tls: DnsOverTlsMode::Strict,
        }
    }

    /// SSIDs that try to end the word, start another one, or act as a pattern.
    const HOSTILE: [&str; 21] = [
        "Home",
        " a  b ",
        "*",
        "a?[b]!c",
        "!Home",
        "back\\slash\\",
        "it's",
        "#x",
        "caf\u{e9}",
        "say \"hi\"",
        "one\"quote",
        "x\" \"Home",
        "\"",
        "\"\"",
        "'\"'\"'",
        "\\\"",
        "\"'\"'\"",
        "[!a]",
        "\\",
        ";x",
        "\u{feff}Home",
    ];

    /// Names that a wrongly written one of [`HOSTILE`] would match.
    const OTHERS: [&str; 6] = ["Other", "x", "say hi", "back", "a", ""];

    /// Names over the characters that mean something to networkd. Always the same ones.
    fn random_ssids(count: usize) -> BTreeSet<String> {
        const ALPHABET: &[u8] = b"\"\"'\\*?[]!-^ #;=%$ab";
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % limit as u64).unwrap()
        };

        (0..count)
            .map(|_| {
                let length = 1 + next(8);
                (0..length)
                    .map(|_| char::from(ALPHABET[next(ALPHABET.len())]))
                    .collect()
            })
            .collect()
    }

    fn loaded_match(link: &Link) -> Match {
        // The user's own file matches more. None of that may be left.
        let own = "[Match]\nName=wl*\nSSID=Other\n";
        load_match(&format!("{own}{}", write(link, &full(), DHCP))).expect("a file that is loaded")
    }

    #[test]
    fn each_ssid_matches_only_itself() {
        for ssid in HOSTILE {
            let loaded = loaded_match(&wifi(ssid));

            assert_eq!(loaded.names, ["wlan0"], "{ssid:?}");
            assert_eq!(loaded.ssids.len(), 1, "{ssid:?}");
            for other in HOSTILE.into_iter().chain(OTHERS) {
                assert_eq!(
                    loaded.matches_ssid(other),
                    other == ssid,
                    "{ssid:?} {other:?}"
                );
            }
        }
    }

    #[test]
    fn each_random_ssid_matches_only_itself() {
        let ssids = random_ssids(500);
        for ssid in &ssids {
            let loaded = loaded_match(&wifi(ssid));

            assert_eq!(loaded.ssids.len(), 1, "{ssid:?}");
            for other in &ssids {
                assert_eq!(
                    loaded.matches_ssid(other),
                    other == ssid,
                    "{ssid:?} {other:?}"
                );
            }
        }
    }

    #[test]
    fn a_double_quote_is_written_in_single_quotes() {
        for (ssid, line) in [
            ("Home", r#"SSID="Home""#),
            ("one\"quote", r#"SSID="one"'"'"quote""#),
            ("x\" \"Home", r#"SSID="x"'"'" "'"'"Home""#),
            ("\"", r#"SSID=""'"'"""#),
            ("*?[]\\!", r#"SSID="\*\?\[\]\\\!""#),
        ] {
            let text = write(&wifi(ssid), &empty(), DHCP);
            assert_eq!(text, format!("[Match]\nName=\nName=wlan0\nSSID=\n{line}\n"));
        }
    }

    #[test]
    fn every_accepted_interface_name_is_kept() {
        for name in ["wlan0", "a.b-c_d", "0x", "0b2", "-5", "1e5", "...", "All"] {
            let loaded = loaded_match(&ethernet(name));
            assert_eq!(loaded.names, [name]);
        }
    }

    #[test]
    fn a_full_profile_is_written_as_designed() {
        let base = Base {
            dhcp: Dhcp::Yes,
            route_metric: Some(1025),
        };
        let expected = "\
[Match]
Name=
Name=wlan0
SSID=
SSID=\"Home\"

[Network]
DHCP=ipv6
Address=192.0.2.10/24
DNS=
DNS=9.9.9.9
DNSOverTLS=yes

[Route]
Gateway=192.0.2.1
Metric=1025

[DHCPv4]
UseDNS=no
UseDNR=no

[DHCPv6]
UseDNS=no
UseDNR=no

[IPv6AcceptRA]
UseDNS=no
UseDNR=no
";

        assert_eq!(write(&wifi("Home"), &full(), base), expected);
    }

    #[test]
    fn only_the_fields_that_are_set_are_written() {
        let only_mode = Profile {
            dns_over_tls: DnsOverTlsMode::Off,
            ..empty()
        };
        assert_eq!(
            write(&ethernet("enp34s0"), &only_mode, DHCP),
            "[Match]\nName=\nName=enp34s0\n\n[Network]\nDNSOverTLS=no\n"
        );

        let only_address = Profile {
            address: full().address,
            ..empty()
        };
        assert_eq!(
            write(&ethernet("enp34s0"), &only_address, DHCP),
            "[Match]\nName=\nName=enp34s0\n\n\
             [Network]\nDHCP=ipv6\nAddress=192.0.2.10/24\n\n\
             [Route]\nGateway=192.0.2.1\nMetric=1024\n"
        );

        let only_servers = write(
            &ethernet("enp34s0"),
            &Profile {
                dns_servers: full().dns_servers,
                ..empty()
            },
            DHCP,
        );
        assert!(only_servers.contains("\n[Network]\nDNS=\nDNS=9.9.9.9\n\n[DHCPv4]\n"));
        assert!(!only_servers.contains("DHCP="));
    }

    #[test]
    fn a_static_address_turns_off_dhcp_for_ipv4_only() {
        for (dhcp, written) in [
            (Dhcp::Yes, "ipv6"),
            (Dhcp::Ipv4, "no"),
            (Dhcp::Ipv6, "ipv6"),
            (Dhcp::No, "no"),
        ] {
            let text = write(&wifi("Home"), &full(), Base { dhcp, ..DHCP });
            assert!(text.contains(&format!("\nDHCP={written}\n")), "{dhcp:?}");
        }
    }

    #[test]
    fn written_files_are_read_back() {
        let random = random_ssids(500);
        let links = HOSTILE
            .into_iter()
            .chain(random.iter().map(String::as_str))
            .map(wifi)
            .chain([ethernet("enp34s0")]);

        for link in links {
            let profiles = [
                full(),
                empty(),
                Profile {
                    address: None,
                    ..full()
                },
                Profile {
                    dns_servers: DnsServers::default(),
                    dns_over_tls: DnsOverTlsMode::Off,
                    ..full()
                },
            ];
            for profile in profiles {
                for dhcp in [Dhcp::Yes, Dhcp::Ipv4, Dhcp::Ipv6, Dhcp::No] {
                    let base = Base {
                        dhcp,
                        route_metric: Some(0),
                    };
                    let text = write(&link, &profile, base);
                    assert_eq!(read(&text), Ok((link.clone(), profile.clone())), "{text}");
                }
            }
        }
    }

    #[test]
    fn a_file_that_was_changed_is_not_read() {
        let text = write(&wifi("Home"), &full(), DHCP);
        for (from, to) in [
            ("[Match]\n", ""),
            ("[Match]\n", "[Match]\nType=wlan\n"),
            ("Name=\n", ""),
            ("Name=wlan0", "Name=wlan*"),
            ("Name=wlan0", "Name=wlan0 eth0"),
            ("Name=wlan0", "Name=123"),
            ("Name=wlan0", "Name="),
            ("SSID=\n", ""),
            ("SSID=\"Home\"\n", ""),
            ("SSID=\"Home\"", "SSID=Home"),
            ("SSID=\"Home\"", "SSID=\"Ho*\""),
            ("SSID=\"Home\"", "SSID=\"Ho\\me\""),
            ("SSID=\"Home\"", "SSID=\"Home\" \"Other\""),
            ("SSID=\"Home\"", "SSID=\"Home\"\nSSID=\"Other\""),
            ("SSID=\"Home\"", "SSID=\""),
            ("SSID=\"Home\"", "SSID=\"Home\\\""),
            ("DHCP=ipv6", "DHCP=yes"),
            ("192.0.2.10/24", "192.0.2.10/024"),
            ("192.0.2.10/24", "192.0.2.10/32"),
            ("192.0.2.10/24", "192.0.2.10"),
            ("Gateway=192.0.2.1", "Gateway=192.0.3.1"),
            ("Metric=1024", "Metric=-1"),
            ("DNS=9.9.9.9", "DNS=9.9.9.9#dns.quad9.net"),
            ("DNSOverTLS=yes", "DNSOverTLS=opportunistic"),
            ("[Route]", "[Rule]"),
            ("[DHCPv6]\nUseDNS=no", "[DHCPv6]\nUseDNS=yes"),
            ("[IPv6AcceptRA]", "# a comment\n[IPv6AcceptRA]"),
        ] {
            assert!(text.contains(from), "{from:?}");
            let changed = text.replacen(from, to, 1);
            assert_eq!(read(&changed), Err(NotOurs), "{from:?} {to:?}");
        }

        for other in ["", "\n", "[Match]\n", text.trim_end(), &format!("{text}\n")] {
            assert_eq!(read(other), Err(NotOurs), "{other:?}");
        }
        assert_eq!(read(&text.replace('\n', "\r\n")), Err(NotOurs));
    }
}
