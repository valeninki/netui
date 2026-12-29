//! What netui and its root helper agree on: which profiles are allowed, and the text of the
//! `.network` file that applies one.
//!
//! The types can only hold values that have passed their checks, so [`file::write`] cannot
//! fail and needs no checks of its own.
//!
//! The other modules do the work of the helper: [`store`] writes the files, [`own_file`] finds
//! the user's file that a profile is based on, and [`service`] takes the calls from netui. They
//! are given the bus and the directories. Nothing here knows the real ones, so no test can
//! reach them. netui uses only names from them, and
//! [`Directories::depend_on_network`](own_file::Directories::depend_on_network). Both use
//! [`bus_error`].

pub mod bus_error;
mod dir;
pub mod file;
mod link;
#[cfg(test)]
mod networkd;
pub mod own_file;
mod profile;
pub mod service;
pub mod store;
#[cfg(test)]
mod strategies;
#[cfg(test)]
mod test_directories;

/// `strategies` is also part of the tests of netui, and has to find the types in both.
#[cfg(test)]
extern crate self as netui_helper;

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
