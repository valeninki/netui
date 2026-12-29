//! The connection to the system bus, how long to wait for an answer on it, and how to stop
//! waiting.

use std::{future::Future, io, net::Ipv4Addr, path::PathBuf, time::Duration};

use netui_helper::own_file::Directories;
use tokio::{fs, net::UdpSocket, sync::watch};
use zbus::{Connection, connection::Builder};

use super::{BackendError, call_error};

pub const BUS: &str = "the system bus";

/// How long netui waits for an answer. zbus itself would wait forever.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// Connecting to the bus, and every call that is not named below.
    pub call: Duration,
    /// Joining a network. The access point, its login server and DHCP can all be slow. If iwd
    /// asks for the passphrase meanwhile, typing it counts as well. iwd itself waits 120 seconds
    /// for it.
    pub join: Duration,
    /// Calls that polkit has to allow first, as it may be asking a person.
    pub authorize: Duration,
    /// Getting a service to give up what the user canceled.
    pub cancel: Duration,
    /// How long a setting has to last before it counts as being in use.
    pub settle: Duration,
    /// For networkd and resolved to use a new profile, and for its gateway to answer.
    pub check: Duration,
    /// For the user to keep a new profile. Without an answer it is undone.
    ///
    /// The helper undoes it as well if netui takes too long. Its limit has to be longer than
    /// everything between applying and keeping a profile.
    pub keep: Duration,
    /// For undoing a mode when a signal or a panic ends netui. If a person has to type a
    /// password, that can take longer. The next start then undoes it.
    pub exit: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            call: Duration::from_secs(10),
            join: Duration::from_secs(90),
            authorize: Duration::from_secs(120),
            cancel: Duration::from_secs(5),
            settle: Duration::from_secs(1),
            check: Duration::from_secs(15),
            keep: Duration::from_secs(30),
            exit: Duration::from_secs(10),
        }
    }
}

/// Where networkd looks for `.network` files, in this order. See `systemd.network(5)`.
const NETWORK_FILES: [&str; 4] = [
    "/etc/systemd/network",
    "/run/systemd/network",
    "/usr/local/lib/systemd/network",
    "/usr/lib/systemd/network",
];

/// The port for packets that nobody answers ("discard").
const DISCARD_PORT: u16 = 9;

/// Where the system bus and the network are, and the limits for using them.
#[derive(Debug, Clone, Default)]
pub struct Bus {
    /// `None` for the real system.
    replaced: Option<Replaced>,
    pub timeouts: Timeouts,
}

/// What a test uses in place of the real system.
#[derive(Debug, Clone)]
struct Replaced {
    address: String,
    /// Holds `net`, `arp`, `etc` and `run` with the `.network` files, and `markers`.
    directory: PathBuf,
}

impl Bus {
    #[cfg(test)]
    pub(crate) fn at(address: &str, directory: PathBuf, timeouts: Timeouts) -> Self {
        Self {
            replaced: Some(Replaced {
                address: address.into(),
                directory,
            }),
            timeouts,
        }
    }

    fn path(&self, real: &str, replaced: &str) -> PathBuf {
        match &self.replaced {
            Some(system) => system.directory.join(replaced),
            None => real.into(),
        }
    }

    /// The directory with one entry per network link.
    pub fn links(&self) -> PathBuf {
        self.path("/sys/class/net", "net")
    }

    pub async fn ifindex(&self, interface: &str) -> Result<i32, BackendError> {
        let failed = |error: &dyn std::fmt::Display| {
            BackendError::Operation(format!("no interface index for {interface}: {error}"))
        };
        fs::read_to_string(self.links().join(interface).join("ifindex"))
            .await
            .map_err(|error| failed(&error))?
            .trim()
            .parse()
            .map_err(|error| failed(&error))
    }

    /// The directories with networkd's files, which netui only reads.
    pub fn network_files(&self) -> Directories {
        let networkd = match &self.replaced {
            Some(system) => vec![system.directory.join("etc"), system.directory.join("run")],
            None => NETWORK_FILES.map(PathBuf::from).into(),
        };
        Directories {
            netui: networkd[1].clone(),
            networkd,
        }
    }

    /// The directory for what the next netui has to know if this one crashes. It is the user's
    /// own, and gone after logging out. Fails if there is none.
    pub fn markers(&self) -> io::Result<PathBuf> {
        if let Some(system) = &self.replaced {
            return Ok(system.directory.join("markers"));
        }
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        runtime
            // The specification says to ignore anything else.
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join("netui"))
            .ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR is not set"))
    }

    /// Whether `host`, which is in the subnet of `interface`, has answered there. To be called
    /// again until it has. Everyone may read the table that the kernel keeps of this.
    pub async fn is_reachable(&self, interface: &str, host: Ipv4Addr) -> io::Result<bool> {
        // The kernel asks for a host only if there is something to send to it.
        if self.replaced.is_none() {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
            // Another interface can be in the same subnet.
            socket.bind_device(Some(interface.as_bytes()))?;
            socket.send_to(&[0], (host, DISCARD_PORT)).await?;
        }
        let table = fs::read_to_string(self.path("/proc/net/arp", "arp")).await?;
        Ok(has_answered(&table, interface, host))
    }

    /// Opens a connection of its own. A call on it fails after `call_timeout`.
    ///
    /// zbus applies that limit to method calls only. It does not cover the property cache
    /// of a proxy, so build every proxy that reads properties without one. It does not cover
    /// calls with flags such as `no_autostart` either, so put those in [`within`].
    pub async fn connect(&self, call_timeout: Duration) -> Result<Connection, BackendError> {
        let connect = async {
            match &self.replaced {
                Some(system) => Builder::address(system.address.as_str()),
                None => Builder::system(),
            }
            .method_timeout(call_timeout)
            .build()
            .await
        };
        within(BUS, self.timeouts.call, async {
            connect.await.map_err(|error| call_error(BUS, error))
        })
        .await
    }
}

/// Whether `/proc/net/arp` has the hardware address of `host`. See `proc_net_arp(5)`.
fn has_answered(table: &str, interface: &str, host: Ipv4Addr) -> bool {
    /// `ATF_COM` of Linux. Without it, the kernel has asked for the address in vain so far.
    const COMPLETE: u32 = 0x2;

    table.lines().skip(1).any(|line| {
        let columns: Vec<_> = line.split_whitespace().collect();
        let [ip, _, flags, _, _, device] = columns[..] else {
            return false;
        };
        let flags = flags.trim_start_matches("0x");
        ip.parse() == Ok(host)
            && device == interface
            && u32::from_str_radix(flags, 16).is_ok_and(|flags| flags & COMPLETE != 0)
    })
}

/// Runs `work`, and drops it if `service` has not answered within `limit`.
pub async fn within<T>(
    service: &str,
    limit: Duration,
    work: impl Future<Output = Result<T, BackendError>>,
) -> Result<T, BackendError> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(BackendError::no_answer(service)))
}

/// Cancels the action that has the matching [`Cancel`].
#[derive(Debug)]
pub struct CancelHandle(watch::Sender<bool>);

impl CancelHandle {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_canceled(&self) -> bool {
        *self.0.borrow()
    }
}

/// Tells a running action that the user no longer wants it.
#[derive(Debug)]
pub struct Cancel(watch::Receiver<bool>);

impl Cancel {
    pub fn new() -> (CancelHandle, Self) {
        let (sender, receiver) = watch::channel(false);
        (CancelHandle(sender), Self(receiver))
    }

    /// For work that has to be done even if the user has canceled the rest.
    pub fn never() -> Self {
        Self::new().1
    }

    pub fn is_requested(&self) -> bool {
        *self.0.borrow()
    }

    /// Returns once the user cancels. Quitting is not canceling, so this never returns if
    /// the handle is dropped.
    pub async fn requested(&mut self) {
        let handle_dropped = self.0.wait_for(|canceled| *canceled).await.is_err();
        if handle_dropped {
            std::future::pending().await
        }
    }

    /// Runs `work`, and drops it if the user cancels first.
    pub async fn before<T>(
        &mut self,
        work: impl Future<Output = Result<T, BackendError>>,
    ) -> Result<T, BackendError> {
        tokio::select! {
            biased;
            // First, because work that is done can no longer be canceled.
            result = work => result,
            () = self.requested() => Err(BackendError::Canceled),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::{collection::vec, prelude::*};

    use super::{NETWORK_FILES, Timeouts, has_answered};
    use crate::strategies::{config, edited, ip, text};

    proptest! {
        #![proptest_config(config())]

        /// The flags are a set of bits, of which 2 means that the address is known.
        #[test]
        fn a_host_has_answered_exactly_if_its_row_says_so(
            rows in vec((ip(), 0..0x40_u32, 0..3_u8), 0..=6),
            asked in 0..6_usize,
            interface in 0..3_u8,
        ) {
            let mut table =
                String::from("IP address HW type Flags HW address Mask Device\n");
            for (ip, flags, device) in &rows {
                table += &format!("{ip} 0x1 0x{flags:x} 02:00:00:00:01:00 * wlan{device}\n");
            }
            let host = rows.get(asked).map_or([192, 0, 2, 1].into(), |row| row.0);

            let expected = rows
                .iter()
                .any(|(ip, flags, device)| *ip == host && flags & 2 != 0 && *device == interface);
            prop_assert_eq!(has_answered(&table, &format!("wlan{interface}"), host), expected);
        }

        #[test]
        fn any_table_can_be_read(
            table in prop_oneof![
                text(60),
                edited("header\n192.0.2.1 0x1 0x2 02:00:00:00:01:00 * wlan0\n".into()),
            ],
        ) {
            let _ = has_answered(&table, "wlan0", [192, 0, 2, 1].into());
        }
    }

    #[test]
    fn the_helper_knows_the_same_directories_of_networkd() {
        let helper = include_str!("../../netui-helper/src/main.rs");
        let list = helper
            .split_once("const NETWORKD: [&str; 4] = [")
            .unwrap()
            .1;
        let list = list.split_once("];").unwrap().0;
        let directories: Vec<_> = list.split('"').skip(1).step_by(2).collect();
        assert_eq!(directories, NETWORK_FILES);
    }

    #[test]
    fn a_gateway_has_answered_once_its_hardware_address_is_known() {
        // As Linux prints it. The second one was asked for in vain.
        let table = "IP address       HW type     Flags       HW address            Mask     Device\n\
                     192.0.2.1        0x1         0x2         02:00:00:00:01:00     *        wlan0\n\
                     192.0.2.2        0x1         0x0         00:00:00:00:00:00     *        wlan0\n\
                     192.0.2.3        0x1         0x6         02:00:00:00:03:00     *        wlan0\n";
        let answered = |interface, host: &str| {
            has_answered(table, interface, host.parse().expect("test address"))
        };

        assert!(answered("wlan0", "192.0.2.1"));
        assert!(!answered("wlan0", "192.0.2.2"));
        assert!(answered("wlan0", "192.0.2.3"));
        assert!(!answered("wlan0", "192.0.2.4"));
        assert!(!answered("eth0", "192.0.2.1"));
        assert!(!has_answered("", "wlan0", [192, 0, 2, 1].into()));
    }

    #[test]
    fn a_profile_has_to_be_kept_within_30_seconds() {
        assert_eq!(Timeouts::default().keep, Duration::from_secs(30));
    }

    /// Or the helper would undo a profile that the user has just kept.
    #[test]
    fn the_helper_waits_longer_than_everything_that_netui_does_with_a_new_profile() {
        let Timeouts {
            call,
            join,
            check,
            keep,
            ..
        } = Timeouts::default();
        // The check of DNS-over-TLS can take as long as the question, and `Keep` comes last.
        let longest = join + check + keep + keep + call;

        assert!(longest <= netui_helper::service::Limits::default().trial);
    }
}
