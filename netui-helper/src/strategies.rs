//! Random values for the property tests. The tests of netui use this file as well.

use std::net::Ipv4Addr;

use netui_helper::{
    DnsOverTlsMode, DnsServers, InterfaceName, Link, Profile, Ssid, StaticAddress,
    file::{Base, Dhcp},
};
use proptest::{
    collection::vec,
    prelude::*,
    sample::select,
    test_runner::{Config, RngSeed},
};

/// Always the same cases, so that no commit fails by chance. For others, set
/// `PROPTEST_RNG_SEED` or `PROPTEST_CASES`.
///
/// Nothing is written down about a case that fails. It becomes a row in an ordinary test.
pub fn config() -> Config {
    let mut config = Config::default();
    if config.rng_seed == RngSeed::Random {
        config.rng_seed = RngSeed::Fixed(0x6e65_7475_6931);
    }
    config.failure_persistence = None;
    config
}

/// Characters that mean something to systemd, a pattern, a terminal or JSON.
const SPECIAL: &[char] = &[
    '"', '\'', '\\', '*', '?', '[', ']', '!', '-', '^', '=', '#', ';', ' ', '\t', '\n', '\r', '/',
    '.', ',', '{', '}', '%', '\0', '\u{1b}', '\u{7f}', '\u{9b}', '\u{a0}', '\u{ad}', '\u{200b}',
    '\u{200c}', '\u{200d}', '\u{202e}', '\u{2028}', '\u{2066}', '\u{20e3}', '\u{fdd0}', '\u{fe0f}',
    '\u{feff}', '\u{fffd}', '\u{ffff}', '\u{2764}', '\u{754c}',
];

/// Any character, but often one that a parser could stumble over.
pub fn character() -> impl Strategy<Value = char> {
    prop_oneof![
        3 => select(SPECIAL),
        2 => prop::char::range(' ', '~'),
        2 => any::<char>(),
    ]
}

/// Up to `length` characters.
pub fn text(length: usize) -> impl Strategy<Value = String> {
    vec(character(), 0..=length).prop_map(String::from_iter)
}

pub fn ssid() -> impl Strategy<Value = Ssid> {
    // Short ones as well, where a single character matters more.
    let characters = prop_oneof![vec(character(), 1..=4), vec(character(), 1..=32)];
    characters.prop_filter_map("no character is left", |characters| {
        let mut name = String::new();
        for character in characters {
            let is_allowed = Ssid::new(character.to_string().as_bytes()).is_ok();
            if is_allowed && name.len() + character.len_utf8() <= 32 {
                name.push(character);
            }
        }
        Ssid::new(name.as_bytes()).ok()
    })
}

pub fn interface_name() -> impl Strategy<Value = InterfaceName> {
    "[A-Za-z0-9_.-]{1,15}".prop_filter_map("a reserved name", |name| InterfaceName::new(&name).ok())
}

pub fn link() -> impl Strategy<Value = Link> {
    prop_oneof![
        interface_name().prop_map(|interface| Link::Ethernet { interface }),
        (interface_name(), ssid()).prop_map(|(interface, ssid)| Link::Wifi { interface, ssid }),
    ]
}

pub fn ip() -> impl Strategy<Value = Ipv4Addr> {
    any::<u32>().prop_map(Ipv4Addr::from_bits)
}

pub fn static_address() -> impl Strategy<Value = StaticAddress> {
    let parts = (ip(), 1..=31_u8, any::<u32>());
    parts.prop_filter_map("an address that is refused", |(address, prefix, host)| {
        let host_bits = u32::MAX >> prefix;
        let gateway = (address.to_bits() & !host_bits) | (host & host_bits);
        StaticAddress::new(address, prefix, Ipv4Addr::from_bits(gateway)).ok()
    })
}

pub fn dns_over_tls() -> impl Strategy<Value = DnsOverTlsMode> {
    select(
        &[
            DnsOverTlsMode::Default,
            DnsOverTlsMode::Off,
            DnsOverTlsMode::Strict,
        ][..],
    )
}

pub fn profile() -> impl Strategy<Value = Profile> {
    let server = ip().prop_filter("a server that is refused", |server| {
        DnsServers::new(vec![*server]).is_ok()
    });
    (
        prop::option::of(static_address()),
        vec(server, 0..=DnsServers::MAX),
        dns_over_tls(),
    )
        .prop_map(|(address, servers, dns_over_tls)| Profile {
            address,
            dns_servers: DnsServers::new(servers).expect("servers that are allowed"),
            dns_over_tls,
        })
}

pub fn base() -> impl Strategy<Value = Base> {
    let dhcp = select(&[Dhcp::Yes, Dhcp::Ipv4, Dhcp::Ipv6, Dhcp::No][..]);
    (dhcp, any::<Option<u32>>()).prop_map(|(dhcp, route_metric)| Base { dhcp, route_metric })
}

/// `text` with one character added, removed, doubled, escaped or replaced. It can stay the same.
pub fn edited(text: String) -> impl Strategy<Value = String> {
    let count = text.chars().count();
    (0..=count, 0..5_u8, character()).prop_map(move |(position, edit, new)| {
        let mut characters: Vec<char> = text.chars().collect();
        let old = characters.get(position).copied();
        match (edit, old) {
            (0, Some(_)) => {
                characters.remove(position);
            }
            (1, Some(old)) => characters.insert(position, old),
            (2, Some(_)) => characters.insert(position, '\\'),
            (3, Some(_)) => characters[position] = new,
            _ => characters.insert(position, new),
        }
        characters.into_iter().collect()
    })
}
