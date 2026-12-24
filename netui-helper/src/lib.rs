//! What netui and its root helper agree on: which profiles are allowed, and the text of the
//! `.network` file that applies one.
//!
//! The types can only hold values that have passed their checks, so [`file::write`] cannot
//! fail and needs no checks of its own.
//!
//! [`store`] is for the helper only. It puts the files into a directory that it is given.
//! Nothing here knows the real one, so no test can reach it.

mod dir;
pub mod file;
mod link;
#[cfg(test)]
mod networkd;
mod profile;
pub mod store;

pub use link::{InterfaceName, Link, Ssid};
pub use profile::{DnsOverTlsMode, DnsServers, Profile, StaticAddress};

use thiserror::Error;

/// Why a profile is refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Invalid {
    #[error("Interface name {name:?} cannot have a profile: {reason}")]
    InterfaceName { name: String, reason: &'static str },
    #[error("Network name {name:?} cannot have a profile: {reason}")]
    Ssid { name: String, reason: &'static str },
    #[error("CIDR prefix must be between 1 and 31")]
    Prefix,
    #[error("{field} {address} cannot be used: {reason}")]
    Address {
        field: &'static str,
        address: std::net::Ipv4Addr,
        reason: &'static str,
    },
    #[error("At most {} DNS servers are allowed", DnsServers::MAX)]
    TooManyDnsServers,
}
