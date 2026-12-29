//! The settings of a profile.

use std::net::Ipv4Addr;

use crate::Invalid;

/// What to change for one link. A field that is not set leaves the user's own file in charge.
/// By default, none is set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    /// Replaces DHCP for IPv4.
    pub address: Option<StaticAddress>,
    pub dns_servers: DnsServers,
    pub dns_over_tls: DnsOverTlsMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DnsOverTlsMode {
    #[default]
    Default,
    Off,
    Strict,
}

impl DnsOverTlsMode {
    pub fn resolved_mode(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::Off => "no",
            Self::Strict => "yes",
        }
    }
}

/// An address with a gateway that is in its subnet. With any other gateway, networkd sets no
/// default route and the link never finishes configuring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticAddress {
    address: Ipv4Addr,
    prefix: u8,
    gateway: Ipv4Addr,
}

impl StaticAddress {
    pub fn new(address: Ipv4Addr, prefix: u8, gateway: Ipv4Addr) -> Result<Self, Invalid> {
        if !(1..=31).contains(&prefix) {
            return Err(Invalid::Prefix);
        }

        let host_bits = u32::MAX >> prefix;
        let subnet = |ip: Ipv4Addr| ip.to_bits() & !host_bits;
        // In a subnet of two addresses, both belong to hosts.
        let is_host =
            |ip: Ipv4Addr| prefix == 31 || ![0, host_bits].contains(&(ip.to_bits() & host_bits));

        for (field, ip) in [("IP address", address), ("Gateway", gateway)] {
            let reason = if !is_unicast(ip) {
                "it is not the address of a host"
            } else if subnet(ip) != subnet(address) {
                "it is outside the subnet of the IP address"
            } else if !is_host(ip) {
                "it is the first or last address of the subnet"
            } else {
                continue;
            };
            return Err(Invalid::Address {
                field,
                address: ip,
                reason,
            });
        }
        if gateway == address {
            return Err(Invalid::Address {
                field: "Gateway",
                address: gateway,
                reason: "it is the same as the IP address",
            });
        }

        Ok(Self {
            address,
            prefix,
            gateway,
        })
    }

    pub fn address(self) -> Ipv4Addr {
        self.address
    }

    pub fn prefix(self) -> u8 {
        self.prefix
    }

    pub fn gateway(self) -> Ipv4Addr {
        self.gateway
    }
}

/// Whether a network can give `ip` to a host. Not so for "this network", loopback, multicast,
/// reserved and broadcast addresses.
fn is_unicast(ip: Ipv4Addr) -> bool {
    !matches!(ip.octets()[0], 0 | 127 | 224..)
}

/// The DNS servers in the order they were given. None means that the setting is not changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnsServers(Vec<Ipv4Addr>);

impl DnsServers {
    pub const MAX: usize = 8;

    pub fn new(servers: Vec<Ipv4Addr>) -> Result<Self, Invalid> {
        if servers.len() > Self::MAX {
            return Err(Invalid::TooManyDnsServers);
        }
        // A loopback address is fine: the server can run on this machine.
        let is_refused =
            |ip: &&Ipv4Addr| ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast();
        if let Some(address) = servers.iter().find(is_refused) {
            return Err(Invalid::Address {
                field: "DNS server",
                address: *address,
                reason: "it is not the address of a host",
            });
        }

        Ok(Self(servers))
    }

    pub fn as_slice(&self) -> &[Ipv4Addr] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use proptest::prelude::*;

    use super::{DnsServers, StaticAddress};
    use crate::{
        Invalid,
        strategies::{config, ip},
    };

    /// The rule of [`StaticAddress::new`] once more: 64 bits, and no masks.
    fn is_allowed(address: Ipv4Addr, prefix: u8, gateway: Ipv4Addr) -> bool {
        const BLOCK: u64 = 1 << 24;
        if prefix == 0 || prefix > 31 {
            return false;
        }
        let [address, gateway] = [address, gateway].map(|ip| u64::from(ip.to_bits()));
        let size = 1_u64 << (32 - prefix);
        let first = address / size * size;
        let hosts = match size {
            2 => first..first + 2,
            _ => first + 1..first + size - 1,
        };
        let is_unicast = |ip| (BLOCK..224 * BLOCK).contains(&ip) && ip / BLOCK != 127;
        address != gateway
            && [address, gateway]
                .iter()
                .all(|ip| hosts.contains(ip) && is_unicast(*ip))
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn an_address_is_accepted_exactly_if_the_rule_says_so(
            address in ip(),
            prefix in prop_oneof![8 => 1..=31_u8, 1 => any::<u8>()],
            other in ip(),
            near in -3..=3_i64,
            choice in 0..4_u8,
        ) {
            let size = 1_i64 << (32 - u32::from(prefix.min(32)));
            let first = i64::from(address.to_bits()) / size * size;
            // Around the address, and around both ends of its subnet.
            let gateway = match choice {
                0 => i64::from(other.to_bits()),
                1 => i64::from(address.to_bits()) + near,
                2 => first + near,
                _ => first + size + near,
            };
            let gateway = Ipv4Addr::from_bits(gateway.clamp(0, u32::MAX.into()) as u32);

            for (address, gateway) in [(address, gateway), (gateway, address)] {
                let accepted = StaticAddress::new(address, prefix, gateway);

                let expected = is_allowed(address, prefix, gateway);
                prop_assert_eq!(accepted.is_ok(), expected, "{}/{} {}", address, prefix, gateway);
                if let Ok(accepted) = accepted {
                    prop_assert_eq!(accepted.address(), address);
                    prop_assert_eq!(accepted.prefix(), prefix);
                    prop_assert_eq!(accepted.gateway(), gateway);
                }
            }
        }
    }

    fn new(address: &str, prefix: u8, gateway: &str) -> Result<StaticAddress, Invalid> {
        StaticAddress::new(address.parse().unwrap(), prefix, gateway.parse().unwrap())
    }

    fn error(address: &str, prefix: u8, gateway: &str) -> String {
        new(address, prefix, gateway)
            .expect_err("a refused address")
            .to_string()
    }

    #[test]
    fn usable_addresses_are_accepted() {
        for (address, prefix, gateway) in [
            ("192.0.2.10", 24, "192.0.2.1"),
            ("192.0.2.254", 24, "192.0.2.253"),
            // These end in 0 and 255, but not in this subnet.
            ("10.0.1.0", 8, "10.0.0.255"),
            ("192.0.2.1", 30, "192.0.2.2"),
            ("192.0.2.0", 31, "192.0.2.1"),
            ("192.0.2.255", 31, "192.0.2.254"),
            ("192.0.2.10", 1, "223.0.0.1"),
        ] {
            let static_address = new(address, prefix, gateway).expect(address);
            assert_eq!(static_address.address().to_string(), address);
            assert_eq!(static_address.prefix(), prefix);
            assert_eq!(static_address.gateway().to_string(), gateway);
        }
    }

    #[test]
    fn only_prefixes_with_room_for_a_gateway_are_accepted() {
        for prefix in [0, 32, 33, 255] {
            assert_eq!(new("192.0.2.10", prefix, "192.0.2.1"), Err(Invalid::Prefix));
        }
    }

    #[test]
    fn addresses_that_no_host_can_have_are_refused() {
        for address in [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert_eq!(
                error(address, 24, "192.0.2.1"),
                format!("IP address {address} cannot be used: it is not the address of a host")
            );
        }
        for address in ["192.0.2.0", "192.0.2.255"] {
            assert_eq!(
                error(address, 24, "192.0.2.1"),
                format!(
                    "IP address {address} cannot be used: \
                     it is the first or last address of the subnet"
                )
            );
        }
    }

    #[test]
    fn the_gateway_must_be_another_host_in_the_subnet() {
        for (gateway, reason) in [
            ("192.0.3.1", "it is outside the subnet of the IP address"),
            ("0.0.0.0", "it is not the address of a host"),
            ("192.0.2.0", "it is the first or last address of the subnet"),
            (
                "192.0.2.255",
                "it is the first or last address of the subnet",
            ),
            ("192.0.2.10", "it is the same as the IP address"),
        ] {
            assert_eq!(
                error("192.0.2.10", 24, gateway),
                format!("Gateway {gateway} cannot be used: {reason}")
            );
        }
    }

    #[test]
    fn up_to_eight_dns_servers_are_accepted_in_their_order() {
        let servers: Vec<_> = (1..=9)
            .rev()
            .map(|last| Ipv4Addr::new(192, 0, 2, last))
            .collect();

        let accepted = DnsServers::new(servers[..8].to_vec()).unwrap();
        assert_eq!(accepted.as_slice(), &servers[..8]);
        assert_eq!(
            DnsServers::new(servers).unwrap_err().to_string(),
            "At most 8 DNS servers are allowed"
        );
        assert!(DnsServers::new(vec![Ipv4Addr::LOCALHOST]).is_ok());
    }

    #[test]
    fn dns_servers_that_cannot_answer_are_refused() {
        for address in ["0.0.0.0", "224.0.0.251", "255.255.255.255"] {
            let servers = vec![Ipv4Addr::new(9, 9, 9, 9), address.parse().unwrap()];
            assert_eq!(
                DnsServers::new(servers).unwrap_err().to_string(),
                format!("DNS server {address} cannot be used: it is not the address of a host")
            );
        }
    }
}
