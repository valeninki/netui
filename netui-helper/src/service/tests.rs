//! The service on a private bus, with mocks of everything that it calls.

#[path = "../../../src/behavior_tests/mock_bus/attacker.rs"]
mod attacker;
#[path = "../../../src/behavior_tests/mock_bus/broker.rs"]
mod broker;
#[path = "../../../src/behavior_tests/mock_bus/daemon.rs"]
mod daemon;
mod dist;
mod mocks;

use std::{fs, future::Future, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

use futures_util::StreamExt;
use proptest::{collection::vec, prelude::*};
use tokio::{sync::oneshot, task::JoinHandle};
use zbus::{
    Connection, MessageStream,
    connection::Builder,
    fdo::{DBusProxy, MonitoringProxy},
    message::{Flags, Message},
    names::BusName,
    proxy,
};

use super::{
    Error, Limits, NAME, PATH, STOPPING, close, parse_address, parse_dns_servers, parse_link, run,
};
use crate::{
    DnsServers, Link, bus_error,
    strategies::{config, text},
    test_directories::TestDirectories,
};
use attacker::{Attacker, Unknown};
use daemon::{CALL_TIMEOUT, PrivateBus};
use mocks::{Answer, Failure, Stuck, System};

const OWN_WIFI: &str = "etc/20-wifi.network";
const HOME: &str = "00-netui-wifi-486f6d65-wlan0.network";
const HOME_DIRECTORY: &str = "00-netui-wifi-486f6d65-wlan0.network.d";
const HOME_SWAP: &str = "00-netui-wifi-486f6d65-wlan0.network.d.swap";
const OLD: [u8; 4] = [9, 9, 9, 9];
const NEW: [u8; 4] = [149, 112, 112, 112];

#[proxy(
    interface = "dev.valentinus.netui1",
    default_service = "dev.valentinus.netui1",
    default_path = "/dev/valentinus/netui1"
)]
trait Helper {
    #[expect(clippy::too_many_arguments)]
    #[zbus(allow_interactive_auth)]
    fn apply(
        &self,
        interface: &str,
        ssid: &[u8],
        address: &[u8],
        gateway: &[u8],
        prefix: u8,
        dns_servers: &[&[u8]],
        dns_over_tls: u8,
    ) -> zbus::Result<()>;
    #[zbus(allow_interactive_auth)]
    fn remove(&self, interface: &str, ssid: &[u8]) -> zbus::Result<()>;
    fn keep(&self) -> zbus::Result<()>;
    fn revert(&self) -> zbus::Result<()>;
}

/// The arguments of `Apply`.
#[derive(Clone, Copy)]
struct Change<'a> {
    interface: &'a str,
    ssid: &'a [u8],
    address: &'a [u8],
    gateway: &'a [u8],
    prefix: u8,
    dns_servers: &'a [&'a [u8]],
    dns_over_tls: u8,
}

/// Only sets DoT to strict, for "Home".
const STRICT: Change = Change {
    interface: "wlan0",
    ssid: b"Home",
    address: &[],
    gateway: &[],
    prefix: 0,
    dns_servers: &[],
    dns_over_tls: 2,
};

/// A program that uses the helper, on a connection of its own.
struct Caller {
    connection: Connection,
    helper: HelperProxy<'static>,
}

impl Caller {
    async fn apply(&self, change: Change<'_>) -> zbus::Result<()> {
        let Change {
            interface,
            ssid,
            address,
            gateway,
            prefix,
            dns_servers,
            dns_over_tls,
        } = change;
        self.helper
            .apply(
                interface,
                ssid,
                address,
                gateway,
                prefix,
                dns_servers,
                dns_over_tls,
            )
            .await
    }

    /// Sets an address and one DNS server, for "Home".
    async fn apply_dns(&self, server: [u8; 4]) -> zbus::Result<()> {
        self.apply(Change {
            address: &[192, 0, 2, 10],
            gateway: &[192, 0, 2, 1],
            prefix: 24,
            dns_servers: &[&server],
            ..STRICT
        })
        .await
    }

    async fn leave(self) {
        self.connection.close().await.unwrap();
    }
}

struct RunningHelper {
    task: JoinHandle<Result<(), Error>>,
    connection: Connection,
    polkit_connection: Connection,
    stop: oneshot::Sender<()>,
}

struct Fixture {
    bus: PrivateBus,
    directories: TestDirectories,
    system: System,
    polkit: Connection,
    networkd: Connection,
    resolved: Connection,
}

const NO_TRIAL: &str = "There is no change of yours to keep or undo";

const LIMITS: Limits = Limits {
    answer: Duration::from_secs(5),
    authorize: Duration::from_secs(5),
    trial: Duration::from_secs(60),
    idle: Duration::from_secs(60),
};

impl Fixture {
    async fn new() -> Self {
        Self::on(PrivateBus::start()).await
    }

    /// `wlan0` is connected to "Home".
    async fn on(bus: PrivateBus) -> Self {
        let directories = TestDirectories::new();
        directories.write(
            OWN_WIFI,
            "[Match]\nName=wl*\n[Network]\nDHCP=yes\nDescription=mine\n\
             [DHCPv4]\nRouteMetric=1025\n",
        );
        directories.write("etc/30-lan.network", "[Match]\nName=eth0\n");
        directories.write("etc/40-tun.network", "[Match]\nName=tun0\n");
        directories.write(
            "etc/50-off.network",
            "[Match]\nName=eth1\n[Link]\nUnmanaged=yes\n",
        );
        let system = System::new(directories.all());
        system.join("Home");
        Self {
            polkit: system.start_polkit(&bus).await,
            networkd: system.start_networkd(&bus).await,
            resolved: system.start_resolved(&bus).await,
            bus,
            directories,
            system,
        }
    }

    async fn start(&self) -> RunningHelper {
        self.start_with(LIMITS).await
    }

    async fn start_with(&self, limits: Limits) -> RunningHelper {
        let helper = self.launch(limits).await;
        wait_until(|| self.is_running()).await;
        // The helper answers its first call after the recovery.
        let result = self.caller().await.helper.keep().await;
        assert_eq!(message(result), NO_TRIAL);
        helper
    }

    /// Like the connections in `main`, these have no time limit for calls. So the tests notice
    /// if the helper has none of its own.
    async fn connect_helper(&self) -> Connection {
        let address = self.bus.address.as_str();
        Builder::address(address).build().await.unwrap()
    }

    /// Does not wait until the helper can be called.
    async fn launch(&self, limits: Limits) -> RunningHelper {
        let connection = self.connect_helper().await;
        let polkit_connection = self.connect_helper().await;
        let (stop, stopped) = oneshot::channel();
        let service = run(
            connection.clone(),
            polkit_connection.clone(),
            self.directories.all(),
            limits,
            async move {
                if stopped.await.is_err() {
                    std::future::pending().await
                }
            },
        );
        RunningHelper {
            task: tokio::spawn(service),
            connection,
            polkit_connection,
            stop,
        }
    }

    /// Runs the helper like a process of its own: what `main` does not wait for never happens.
    /// Otherwise, the connection of the helper outlives it in these tests.
    async fn launch_process(&self) -> std::thread::JoinHandle<Result<(), Error>> {
        let (address, directories) = (self.bus.address.clone(), self.directories.all());
        let process = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let connect = || Builder::address(address.as_str()).build();
                let (bus, polkit_bus) = (connect().await.unwrap(), connect().await.unwrap());
                let never = std::future::pending();
                let result = run(bus.clone(), polkit_bus, directories, LIMITS, never).await;
                close(bus, LIMITS).await;
                result
            })
        });
        wait_until(|| self.is_running()).await;
        process
    }

    async fn is_running(&self) -> bool {
        let bus = DBusProxy::new(&self.networkd).await.unwrap();
        let name = BusName::try_from(NAME).unwrap();
        bus.name_has_owner(name).await.unwrap()
    }

    async fn caller(&self) -> Caller {
        let connection = self.bus.connect().await;
        let helper = HelperProxy::new(&connection).await.unwrap();
        Caller { connection, helper }
    }

    /// Has a kept profile for "Home" with the DNS server [`OLD`].
    async fn keep_old(&self) {
        let caller = self.caller().await;
        caller.apply_dns(OLD).await.unwrap();
        caller.helper.keep().await.unwrap();
        self.system.take_log();
    }

    /// The DNS servers that networkd uses for `wlan0`.
    fn dns(&self) -> Vec<String> {
        let text = self.system.text("wlan0");
        let servers = text.lines().filter_map(|line| line.strip_prefix("DNS="));
        let servers = servers.filter(|server| !server.is_empty());
        servers.map(str::to_owned).collect()
    }

    /// The names in netui's directory.
    fn files(&self) -> Vec<String> {
        self.directories.names("run")
    }

    /// Makes `.swap` one that the helper cannot remove: it removes only files and links.
    fn block_swap(&self) -> PathBuf {
        let swap = self.directories.path(&format!("run/{HOME_SWAP}"));
        fs::create_dir_all(swap.join("directory")).unwrap();
        fs::set_permissions(&swap, fs::Permissions::from_mode(0o755)).unwrap();
        swap
    }

    fn is_on_trial(&self) -> bool {
        let marker = format!("run/{HOME_DIRECTORY}/not-kept");
        self.directories.path(&marker).exists()
    }
}

impl RunningHelper {
    /// Ends the helper without giving it a chance to do anything.
    async fn crash(self, fixture: &Fixture) {
        self.task.abort();
        assert!(self.task.await.unwrap_err().is_cancelled());
        self.connection.close().await.unwrap();
        self.polkit_connection.close().await.unwrap();
        wait_until(|| async { !fixture.is_running().await }).await;
    }

    /// What `run` returned. As in `main`, the connection is closed after that.
    async fn ended(self) -> Result<(), Error> {
        let result = tokio::time::timeout(CALL_TIMEOUT, self.task).await;
        let result = result.expect("the helper is still running").unwrap();
        // Less than the limit that `close` has itself, so that this notices if it is needed.
        let closed = tokio::time::timeout(LIMITS.answer, close(self.connection, LIMITS)).await;
        closed.expect("something still uses the connection");
        self.polkit_connection.close().await.unwrap();
        result
    }
}

async fn wait_until<F: Future<Output = bool>>(mut condition: impl FnMut() -> F) {
    let waiting = async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let result = tokio::time::timeout(CALL_TIMEOUT, waiting).await;
    result.expect("it never happened");
}

/// The name and the message of a D-Bus error.
fn error(result: zbus::Result<()>) -> (String, String) {
    let error = result.unwrap_err();
    let Some((name, message)) = bus_error::reply(&error) else {
        panic!("not an error reply: {error:?}")
    };
    (name.to_string(), message.unwrap_or_default().into())
}

fn message(result: zbus::Result<()>) -> String {
    error(result).1
}

// ---------------------------------------------------------------------------
// Keeping and undoing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_kept_profile_stays() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let caller = fixture.caller().await;

    caller.apply_dns(NEW).await.unwrap();
    // networkd uses it before the caller is told, on top of the user's own file.
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
    let text = fixture.system.text("wlan0");
    assert!(text.contains("Description=mine"));
    assert!(text.ends_with(
        "[Match]\nName=\nName=wlan0\nSSID=\nSSID=\"Home\"\n\n\
         [Network]\nDHCP=ipv6\nAddress=192.0.2.10/24\nDNS=\nDNS=149.112.112.112\nDNSOverTLS=yes\n\n\
         [Route]\nGateway=192.0.2.1\nMetric=1025\n\n\
         [DHCPv4]\nUseDNS=no\nUseDNR=no\n\n\
         [DHCPv6]\nUseDNS=no\nUseDNR=no\n\n\
         [IPv6AcceptRA]\nUseDNS=no\nUseDNR=no\n"
    ));
    assert!(fixture.is_on_trial());

    caller.helper.keep().await.unwrap();
    assert!(!fixture.is_on_trial());
    caller.leave().await;
    helper.stop.send(()).unwrap();
    helper.task.await.unwrap().unwrap();
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY]);
}

/// How a change ends without being kept.
#[derive(Debug, Clone, Copy)]
enum End {
    Revert,
    CallerLeaves,
    TimeRunsOut,
    HelperIsStopped,
    HelperCrashes,
}

#[tokio::test]
async fn a_change_that_is_not_kept_is_undone() {
    for end in [
        End::Revert,
        End::CallerLeaves,
        End::TimeRunsOut,
        End::HelperIsStopped,
        End::HelperCrashes,
    ] {
        for has_old in [false, true] {
            undone_by(end, has_old).await;
        }
    }
}

async fn undone_by(end: End, has_old: bool) {
    let context = format!("{end:?}, old version: {has_old}");
    let fixture = Fixture::new().await;
    let limits = match end {
        End::TimeRunsOut => Limits {
            trial: Duration::from_millis(300),
            ..LIMITS
        },
        _ => LIMITS,
    };
    let helper = fixture.start_with(limits).await;
    if has_old {
        fixture.keep_old().await;
    }
    let (before, files) = (fixture.system.text("wlan0"), fixture.files());

    let caller = fixture.caller().await;
    caller.apply_dns(NEW).await.expect(&context);
    assert_eq!(fixture.dns(), ["149.112.112.112"], "{context}");

    match end {
        End::Revert => caller.helper.revert().await.expect(&context),
        End::CallerLeaves => caller.leave().await,
        End::TimeRunsOut => {}
        End::HelperIsStopped => {
            helper.stop.send(()).unwrap();
            helper.task.await.unwrap().expect(&context);
        }
        End::HelperCrashes => {
            helper.crash(&fixture).await;
            assert_eq!(fixture.dns(), ["149.112.112.112"], "{context}");
            // The next one takes no calls before it is done.
            fixture.start().await;
            assert_eq!(fixture.system.text("wlan0"), before, "{context}");
        }
    }

    wait_until(|| async { fixture.system.text("wlan0") == before }).await;
    wait_until(|| async { fixture.files() == files }).await;
    assert!(!fixture.is_on_trial(), "{context}");
}

#[tokio::test]
async fn only_the_caller_decides_about_its_change() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let (caller, other) = (fixture.caller().await, fixture.caller().await);
    let nothing = NO_TRIAL;
    assert_eq!(message(caller.helper.keep().await), nothing);
    assert_eq!(message(caller.helper.revert().await), nothing);

    caller.apply_dns(NEW).await.unwrap();
    assert_eq!(message(other.helper.keep().await), nothing);
    assert_eq!(message(other.helper.revert().await), nothing);
    other.leave().await;
    assert!(fixture.is_on_trial());

    caller.helper.keep().await.unwrap();
    assert_eq!(message(caller.helper.revert().await), nothing);
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
}

#[tokio::test]
async fn another_change_has_to_wait() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let (caller, other) = (fixture.caller().await, fixture.caller().await);
    caller.apply_dns(NEW).await.unwrap();

    let busy = "Another change has not been kept or undone yet";
    for caller in [&caller, &other] {
        assert_eq!(message(caller.apply_dns(OLD).await), busy);
        let ethernet = Change {
            interface: "eth0",
            ssid: &[],
            ..STRICT
        };
        assert_eq!(message(caller.apply(ethernet).await), busy);
        assert_eq!(message(caller.helper.remove("wlan0", b"Home").await), busy);
    }
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY]);

    caller.helper.keep().await.unwrap();
    other.apply_dns(OLD).await.unwrap();
    assert_eq!(fixture.dns(), ["9.9.9.9"]);
}

#[tokio::test]
async fn removing_a_profile_need_not_be_kept() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    fixture.keep_old().await;

    let caller = fixture.caller().await;
    caller.helper.remove("wlan0", b"Other").await.unwrap();
    assert_eq!(fixture.dns(), ["9.9.9.9"]);
    caller.helper.remove("wlan0", b"Home").await.unwrap();
    assert_eq!(fixture.system.text("wlan0"), before);
    caller.leave().await;

    // Not even networkd has to know the interface.
    let caller = fixture.caller().await;
    caller.helper.remove("gone0", b"").await.unwrap();
    assert!(fixture.files().is_empty());
}

/// Nobody can keep a change alive by calling the helper again and again.
#[tokio::test]
async fn calls_do_not_postpone_the_undo() {
    let fixture = Fixture::new().await;
    let limits = Limits {
        trial: Duration::from_millis(500),
        ..LIMITS
    };
    let _helper = fixture.start_with(limits).await;
    let (caller, other) = (fixture.caller().await, fixture.caller().await);
    caller.apply_dns(NEW).await.unwrap();

    let calls = tokio::spawn(async move {
        loop {
            assert_eq!(message(other.helper.keep().await), NO_TRIAL);
        }
    });
    wait_until(|| async { !fixture.is_on_trial() }).await;
    assert!(!calls.is_finished());
    calls.abort();
}

/// The audit promises this one. The other tests set limits of their own.
#[test]
fn a_change_is_on_trial_for_three_minutes() {
    assert_eq!(Limits::default().trial, Duration::from_secs(3 * 60));
}

// ---------------------------------------------------------------------------
// The user's own file
// ---------------------------------------------------------------------------

/// Once a profile is in use, networkd reports netui's own file.
#[tokio::test]
async fn a_new_version_is_based_on_the_users_file_and_not_on_netui() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    let base = |file: &str| {
        let link = fixture.directories.path(&format!("run/{file}.d/base"));
        fs::read_link(link).unwrap()
    };
    let own = fixture.directories.path(OWN_WIFI);
    fixture
        .directories
        .write("etc/20-wifi.network.d/mine.conf", "[Link]\nMTUBytes=1400\n");

    // The same network again and again, and then another one, while "Home" is in use.
    for server in [OLD, NEW, OLD] {
        caller.apply_dns(server).await.unwrap();
        caller.helper.keep().await.unwrap();

        assert_eq!(base(HOME), own);
        let files = fixture.directories.names(&format!("run/{HOME_DIRECTORY}"));
        assert_eq!(files, ["10-mine.conf", "99-netui.conf", "base"]);
        let text = fixture.system.text("wlan0");
        assert!(text.starts_with("[Match]\nName=wl*\n"));
        assert_eq!(text.matches("MTUBytes=1400").count(), 1);
        assert_eq!(text.matches("SSID=\"Home\"").count(), 1);
        // From the user's file. That of netui says `DHCP=ipv6`.
        assert!(text.contains("DHCP=ipv6\n") && text.contains("Metric=1025\n"));
    }
    let cafe = Change {
        ssid: b"Cafe",
        ..STRICT
    };
    caller.apply(cafe).await.unwrap();
    caller.helper.keep().await.unwrap();
    assert_eq!(base("00-netui-wifi-43616665-wlan0.network"), own);

    // "Home" can go without taking "Cafe" with it.
    caller.helper.remove("wlan0", b"Home").await.unwrap();
    fixture.system.join("Cafe");
    let text = fixture.system.text("wlan0");
    assert!(text.contains("Description=mine") && text.contains("SSID=\"Cafe\""));
    assert!(!text.contains("SSID=\"Home\""));
}

#[tokio::test]
async fn an_address_does_not_go_with_a_file_that_has_one() {
    let fixture = Fixture::new().await;
    let own = "etc/20-wifi.network.d/address.conf";
    fixture
        .directories
        .write(own, "[Network]\nAddress=192.0.2.5/24\n");
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;

    assert_eq!(
        message(caller.apply_dns(NEW).await),
        format!(
            "{} already sets an IP address, so the profile can only change DNS servers and DoT",
            fixture.directories.path(own).display()
        )
    );
    assert!(fixture.files().is_empty());
    caller.apply(STRICT).await.unwrap();
}

#[tokio::test]
async fn only_managed_links_of_the_right_type_can_have_a_profile() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;

    for (interface, ssid, expected) in [
        ("eth1", "", "systemd-networkd does not manage eth1"),
        (
            "tun0",
            "",
            "tun0 is of type \"none\", which does not go with this profile",
        ),
        (
            "eth0",
            "Home",
            "eth0 is of type \"ether\", which does not go with this profile",
        ),
        (
            "wlan0",
            "",
            "wlan0 is of type \"wlan\", which does not go with this profile",
        ),
        (
            "lan",
            "",
            "lan is another name of eth0. A profile needs the main one",
        ),
        (
            "gone0",
            "",
            "systemd-networkd: org.freedesktop.resolve1.NoSuchLink: Link gone0 not known",
        ),
    ] {
        let change = Change {
            interface,
            ssid: ssid.as_bytes(),
            ..STRICT
        };
        let result = caller.apply(change).await;
        assert_eq!(message(result), expected, "{interface} {ssid}");
    }
    assert!(fixture.files().is_empty());

    let ethernet = Change {
        interface: "eth0",
        ssid: &[],
        ..STRICT
    };
    caller.apply(ethernet).await.unwrap();
    assert!(fixture.system.text("eth0").contains("DNSOverTLS=yes"));
}

// ---------------------------------------------------------------------------
// Who may call, and with what
// ---------------------------------------------------------------------------

const DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";

#[tokio::test]
async fn nothing_changes_without_authorization() {
    let fixture = Fixture::new().await;
    let limits = Limits {
        authorize: Duration::from_millis(300),
        ..LIMITS
    };
    let _helper = fixture.start_with(limits).await;
    fixture.keep_old().await;
    let caller = fixture.caller().await;
    let files = fixture.files();

    for (answer, name, expected) in [
        (
            Answer::No,
            DENIED,
            "Not authorized: polkit does not allow it",
        ),
        (
            Answer::NeedsPerson,
            "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
            "Not authorized: polkit has to ask for a password, but cannot",
        ),
        (
            Answer::Waits,
            DENIED,
            "Not authorized: polkit did not finish in time",
        ),
    ] {
        fixture.system.state().answer = answer;
        let expected = (name.to_owned(), expected.to_owned());
        assert_eq!(error(caller.apply_dns(NEW).await), expected);
        assert_eq!(
            error(caller.helper.remove("wlan0", b"Home").await),
            expected
        );

        let log = fixture.system.take_log();
        assert!(!log.contains(&"reload".into()), "{log:?}");
        // The question must not stay on the screen.
        let canceled = log.iter().filter(|entry| *entry == "cancel").count();
        assert_eq!(canceled, if answer == Answer::Waits { 2 } else { 0 });
    }

    fixture.polkit.clone().close().await.unwrap();
    let expected = (
        DENIED.to_owned(),
        "Not authorized: polkit is not running".to_owned(),
    );
    assert_eq!(error(caller.apply_dns(NEW).await), expected);
    assert_eq!(
        error(caller.helper.remove("wlan0", b"Home").await),
        expected
    );

    assert_eq!(fixture.dns(), ["9.9.9.9"]);
    assert_eq!(fixture.files(), files);
}

#[tokio::test]
async fn polkit_is_asked_about_the_caller() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    let name = caller.connection.unique_name().unwrap().clone();
    let question = |flags| {
        format!(
            "system-bus-name {name} wants dev.valentinus.netui1.change-profile, \
             flags {flags}, 0 details, may cancel: true"
        )
    };

    caller.helper.remove("wlan0", b"Home").await.unwrap();
    assert_eq!(fixture.system.take_log(), [question(1)]);

    // polkit may only ask a person if the caller allows that.
    let arguments = ("wlan0", b"Home".as_slice());
    let connection = &caller.connection;
    connection
        .call_method(Some(NAME), PATH, Some(NAME), "Remove", &arguments)
        .await
        .unwrap();
    assert_eq!(fixture.system.take_log(), [question(0)]);
}

#[tokio::test]
async fn a_caller_that_left_while_polkit_was_asking_changes_nothing() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let (caller, other) = (fixture.caller().await, fixture.caller().await);
    let connection = caller.connection.clone();
    let name = connection.unique_name().unwrap().clone();

    fixture.system.state().answer = Answer::Waits;
    let asking = tokio::spawn(async move { caller.apply_dns(NEW).await });
    wait_until(|| async { !fixture.system.state().log.is_empty() }).await;
    connection.close().await.unwrap();
    assert!(asking.await.unwrap().is_err());
    let bus = DBusProxy::new(&other.connection).await.unwrap();
    wait_until(|| async { !bus.name_has_owner(name.clone().into()).await.unwrap() }).await;
    fixture.system.state().answer = Answer::Yes;

    // The helper takes one request after the other, so that one is over after this.
    tokio::time::sleep(Duration::from_millis(100)).await;
    other.apply(STRICT).await.unwrap();
    let log = fixture.system.take_log();
    assert_eq!(log.iter().filter(|entry| *entry == "reload").count(), 1);
}

/// In the other order, a caller that leaves between the two would never be noticed. Only the time
/// limit would then undo its change. A test cannot make a caller leave at that very moment, so
/// this one reads along on the bus.
#[tokio::test]
async fn the_helper_watches_a_caller_before_it_checks_that_it_is_there() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let caller = fixture.caller().await;
    let name = |connection: &Connection| connection.unique_name().unwrap().to_string();
    let (helper, name) = (name(&helper.connection), name(&caller.connection));

    let connection = fixture.bus.connect().await;
    let messages = MessageStream::from(&connection);
    let monitor = MonitoringProxy::new(&connection).await.unwrap();
    monitor.become_monitor(&[], 0).await.unwrap();
    caller.apply(STRICT).await.unwrap();

    // What the helper asks the bus itself about the caller.
    let questions = messages.filter_map(|message| {
        let message = message.unwrap();
        let header = message.header();
        let is_question = header.sender().is_some_and(|sender| *sender == *helper)
            && header
                .destination()
                .is_some_and(|to| *to == "org.freedesktop.DBus");
        let body = message.body();
        let is_about_caller = body
            .deserialize::<&str>()
            .is_ok_and(|text| text.contains(&name));
        let member = header.member().map(ToString::to_string);
        std::future::ready(member.filter(|_| is_question && is_about_caller))
    });
    let questions = questions.take(2).collect::<Vec<_>>();
    let questions = tokio::time::timeout(CALL_TIMEOUT, questions).await;
    assert_eq!(questions.unwrap(), ["AddMatch", "NameHasOwner"]);
}

const LIMIT: &str = "org.freedesktop.DBus.Error.LimitsExceeded";
const TOO_MANY: &str = "Too many requests are waiting for authorization";

/// Calls `Remove`, and tells the bus that no answer is needed. Such calls do not count for its
/// limit on `connection`, only on the helper.
async fn ask_to_remove(connection: &Connection) {
    let call = Message::method_call(PATH, "Remove")
        .destination(NAME)
        .interface(NAME)
        .with_flags(Flags::ALLOW_INTERACTIVE_AUTH)
        .with_flags(Flags::NO_REPLY_EXPECTED)
        .build(&("wlan0", b"Home".as_slice()))
        .unwrap();
    connection.send(&call).await.unwrap();
}

/// Without a limit, these would use up the calls that the bus allows the helper.
#[tokio::test]
async fn one_connection_cannot_block_the_helper() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    let caller = fixture.caller().await;
    caller.apply_dns(NEW).await.unwrap();

    let attacker = fixture.caller().await;
    let name = attacker.connection.unique_name().unwrap().to_string();
    fixture.system.state().waits_for = Some(name.clone());
    fixture.system.take_log();
    for _ in 0..200 {
        ask_to_remove(&attacker.connection).await;
    }
    assert_eq!(
        error(attacker.helper.remove("wlan0", b"Home").await),
        (LIMIT.to_owned(), TOO_MANY.to_owned())
    );
    // The helper refuses a call at once, but asks the bus for the user before it asks polkit. So
    // the answer above can be here before the first question is there.
    wait_until(|| async { !fixture.system.state().log.is_empty() }).await;

    caller.helper.revert().await.unwrap();
    assert_eq!(fixture.system.text("wlan0"), before);
    caller.apply_dns(NEW).await.unwrap();
    // Only now, so that a second question would have had the time to get there too.
    let log = fixture.system.take_log();
    assert_eq!(log.iter().filter(|entry| entry.contains(&name)).count(), 1);
}

/// See `questions::tests` for more than one user. The bus of the tests has only one.
#[tokio::test]
async fn a_user_can_have_four_questions_open_on_all_connections() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    fixture.system.state().answer = Answer::Waits;
    let mut connections = Vec::new();
    for expected in 1..=4 {
        let connection = fixture.bus.connect().await;
        ask_to_remove(&connection).await;
        connections.push(connection);
        wait_until(|| async { fixture.system.state().questions.len() == expected }).await;
    }

    let caller = fixture.caller().await;
    let refused = (LIMIT.to_owned(), TOO_MANY.to_owned());
    assert_eq!(error(caller.apply_dns(NEW).await), refused);
    // Leaving the bus does not take a question back.
    connections.pop().unwrap().close().await.unwrap();
    assert_eq!(error(caller.apply_dns(NEW).await), refused);
    assert_eq!(fixture.system.state().questions.len(), 4);

    fixture.system.state().answer = Answer::Yes;
    wait_until(|| async { caller.apply_dns(NEW).await.is_ok() }).await;
}

#[tokio::test]
async fn polkit_has_a_connection_of_its_own() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let caller = fixture.caller().await;
    caller.helper.remove("wlan0", b"Home").await.unwrap();

    let name = |connection: &Connection| connection.unique_name().unwrap().to_string();
    let asked_by = fixture.system.state().asked_by.clone().unwrap();
    assert_eq!(asked_by, name(&helper.polkit_connection));
    assert_ne!(asked_by, name(&helper.connection));
}

#[tokio::test]
async fn a_polkit_that_hangs_does_not_stop_the_helper() {
    let fixture = Fixture::new().await;
    let limits = Limits {
        answer: Duration::from_millis(300),
        authorize: Duration::from_millis(300),
        idle: Duration::from_millis(300),
        ..LIMITS
    };
    let helper = fixture.start_with(limits).await;
    let caller = fixture.caller().await;
    fixture.system.state().answer = Answer::Waits;
    fixture.system.state().stuck = Some(Stuck::Cancel);

    let result = tokio::time::timeout(CALL_TIMEOUT, caller.apply_dns(NEW)).await;
    let result = result.expect("an answer");
    let expected = "Not authorized: polkit did not finish in time";
    assert_eq!(message(result), expected);
    helper.ended().await.unwrap();
}

#[tokio::test]
async fn revert_cancels_a_change_that_waits_for_polkit() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let (caller, other) = (fixture.caller().await, fixture.caller().await);
    fixture.system.state().answer = Answer::Waits;
    // Not affected by what `caller` does.
    ask_to_remove(&other.connection).await;
    wait_until(|| async { fixture.system.state().questions.len() == 1 }).await;
    let others = fixture.system.state().questions.clone();

    let apply = async {
        let result = caller.apply_dns(NEW).await;
        assert_eq!(message(result), "Canceled before it was authorized");
    };
    let revert = async {
        wait_until(|| async { fixture.system.state().questions.len() == 2 }).await;
        fixture.system.state().stuck = Some(Stuck::Cancel);
        let revert = async {
            caller.helper.revert().await.unwrap();
            // The question is no longer on the screen, so the caller could ask again at once.
            assert_eq!(fixture.system.state().questions, others);
        };
        let polkit_goes_on = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            fixture.system.state().stuck = None;
        };
        tokio::join!(revert, polkit_goes_on);
        assert_eq!(message(caller.helper.revert().await), NO_TRIAL);
    };
    tokio::join!(apply, revert);

    fixture.system.state().answer = Answer::Yes;
    wait_until(|| async { fixture.system.state().questions.is_empty() }).await;
    assert!(!fixture.is_on_trial());
    caller.apply_dns(NEW).await.unwrap();
    assert!(fixture.is_on_trial());
}

/// A removal need not be kept, so it cannot be reverted either.
#[tokio::test]
async fn revert_does_not_cancel_a_removal() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    fixture.keep_old().await;
    let caller = fixture.caller().await;
    fixture.system.state().answer = Answer::Waits;
    ask_to_remove(&caller.connection).await;
    wait_until(|| async { !fixture.system.state().questions.is_empty() }).await;

    assert_eq!(message(caller.helper.revert().await), NO_TRIAL);
    assert_eq!(fixture.system.state().questions.len(), 1);
    fixture.system.state().answer = Answer::Yes;
    wait_until(|| async { fixture.files().is_empty() }).await;
}

/// Whatever the helper is doing with an `Apply`, a `Revert` right after it ends the change.
#[tokio::test]
async fn revert_right_after_a_change_ends_it() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    let caller = fixture.caller().await;
    for delay in 0..40 {
        let revert = async {
            tokio::time::sleep(Duration::from_micros(delay * 250)).await;
            caller.helper.revert().await
        };
        let (applied, reverted) = tokio::join!(caller.apply_dns(NEW), revert);
        reverted.unwrap();
        if let Err(error) = applied
            && let Some((_, message)) = bus_error::reply(&error)
        {
            assert_eq!(message.unwrap(), "Canceled before it was authorized");
        }
        assert_eq!(fixture.system.text("wlan0"), before);
        assert!(fixture.files().is_empty());
    }
}

#[tokio::test]
async fn invalid_arguments_are_refused_before_anyone_is_asked() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    let address = Change {
        address: &[192, 0, 2, 10],
        gateway: &[192, 0, 2, 1],
        prefix: 24,
        ..STRICT
    };
    let four_bytes = "An IPv4 address must have 4 bytes";
    let too_many: Vec<&[u8]> = vec![&OLD; 9];

    for (change, expected) in [
        (
            Change {
                interface: "../../etc",
                ..STRICT
            },
            "Interface name \"../../etc\" cannot have a profile: only A-Z",
        ),
        (
            Change {
                interface: "",
                ..STRICT
            },
            "Interface name \"\" cannot have a profile: it is empty",
        ),
        (
            Change {
                ssid: b"Home\n[Network]",
                ..STRICT
            },
            "Network name \"Home\\n[Network]\" cannot have a profile: it contains a control",
        ),
        (
            Change {
                ssid: &[0xff],
                ..STRICT
            },
            "Network name \"\u{fffd}\" cannot have a profile: it is not valid UTF-8",
        ),
        (
            Change {
                gateway: &[192, 0, 3, 1],
                ..address
            },
            "Gateway 192.0.3.1 cannot be used: it is outside the subnet",
        ),
        (
            Change {
                prefix: 32,
                ..address
            },
            "CIDR prefix must be between 1 and 31",
        ),
        (
            Change {
                prefix: 0,
                ..address
            },
            "CIDR prefix must be between 1 and 31",
        ),
        // Parts of an address are not the same as none.
        (
            Change {
                gateway: &[],
                ..address
            },
            four_bytes,
        ),
        (
            Change {
                address: &[],
                ..address
            },
            four_bytes,
        ),
        (
            Change {
                prefix: 24,
                ..STRICT
            },
            four_bytes,
        ),
        (
            Change {
                address: &[0; 16],
                ..address
            },
            four_bytes,
        ),
        (
            Change {
                dns_servers: &[&OLD, &[]],
                ..STRICT
            },
            four_bytes,
        ),
        (
            Change {
                dns_servers: &[&[0; 4]],
                ..STRICT
            },
            "DNS server 0.0.0.0 cannot be used",
        ),
        (
            Change {
                dns_servers: &too_many,
                ..STRICT
            },
            "At most 8 DNS servers are allowed",
        ),
        (
            Change {
                dns_over_tls: 3,
                ..STRICT
            },
            "The DNS-over-TLS mode must be 0, 1 or 2",
        ),
    ] {
        let (name, message) = error(caller.apply(change).await);
        assert_eq!(name, "org.freedesktop.DBus.Error.InvalidArgs", "{message}");
        assert!(message.starts_with(expected), "{message}");
    }
    let (name, _) = error(caller.helper.remove("all", b"").await);
    assert_eq!(name, "org.freedesktop.DBus.Error.InvalidArgs");

    assert!(fixture.system.take_log().is_empty());
    assert!(fixture.files().is_empty());
}

#[tokio::test]
async fn each_mode_has_its_own_number() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    for (dns_over_tls, expected) in [
        (0, None),
        (1, Some("DNSOverTLS=no")),
        (2, Some("DNSOverTLS=yes")),
    ] {
        let change = Change {
            dns_servers: &[&OLD],
            dns_over_tls,
            ..STRICT
        };
        caller.apply(change).await.unwrap();
        let text = fixture.system.text("wlan0");
        let mode = text.lines().find(|line| line.starts_with("DNSOverTLS="));
        assert_eq!(mode, expected);
        caller.helper.revert().await.unwrap();
    }
}

/// Bytes for an IPv4 address, often as many as it needs.
fn ip_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        3 => vec(any::<u8>(), 4),
        1 => vec(any::<u8>(), 0..=17),
        1 => Just(Vec::new()),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn a_link_is_what_the_arguments_say(
        interface in prop_oneof!["[a-z0-9.]{0,16}", text(8)],
        ssid in prop_oneof![
            r"[ -\x7e]{0,33}".prop_map(String::into_bytes),
            vec(any::<u8>(), 0..=40),
        ],
    ) {
        let Ok(link) = parse_link(&interface, &ssid) else {
            return Ok(());
        };
        prop_assert_eq!(link.interface().as_str(), &interface);
        prop_assert!((1..=15).contains(&interface.len()) && ssid.len() <= 32);
        match link {
            Link::Ethernet { .. } => prop_assert!(ssid.is_empty()),
            Link::Wifi { ssid: name, .. } => prop_assert_eq!(name.as_str().as_bytes(), &ssid),
        }
    }

    #[test]
    fn addresses_have_four_bytes(
        address in ip_bytes(),
        prefix in 0..=33_u8,
        gateway in ip_bytes(),
        servers in vec(ip_bytes(), 0..=10),
    ) {
        match parse_address(&address, prefix, &gateway) {
            Ok(None) => prop_assert!(address.is_empty() && gateway.is_empty() && prefix == 0),
            Ok(Some(parsed)) => {
                prop_assert_eq!(&parsed.address().octets()[..], &address);
                prop_assert_eq!(&parsed.gateway().octets()[..], &gateway);
                prop_assert_eq!(parsed.prefix(), prefix);
            }
            Err(_) => {}
        }
        // One that fits, because two random ones hardly ever do.
        if let [a, b, c, d] = address[..] {
            let near = [a, b, c, d ^ 1];
            if let Ok(parsed) = parse_address(&address, 24, &near) {
                prop_assert_eq!(parsed.unwrap().gateway().octets(), near);
            }
        }
        if let Ok(parsed) = parse_dns_servers(&servers) {
            let bytes: Vec<_> = parsed.as_slice().iter().map(|ip| ip.octets().to_vec()).collect();
            prop_assert_eq!(&bytes, &servers);
            prop_assert!(servers.len() <= DnsServers::MAX);
        }
    }
}

/// The bus lets through far more than any profile needs.
#[tokio::test]
async fn very_large_arguments_are_refused_before_anyone_is_asked() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    let long_name = vec![b'a'; 1_000_000];
    let many_servers: Vec<&[u8]> = vec![&OLD; 100_000];

    let name = Change {
        ssid: &long_name,
        ..STRICT
    };
    let servers = Change {
        dns_servers: &many_servers,
        ..STRICT
    };
    for result in [
        caller.apply(name).await,
        caller.helper.remove("wlan0", &long_name).await,
        caller.apply(servers).await,
    ] {
        let (name, _) = error(result);
        assert_eq!(name, "org.freedesktop.DBus.Error.InvalidArgs");
    }

    assert!(fixture.system.take_log().is_empty());
    assert!(fixture.files().is_empty());
    // Whoever sent this has not used up anything.
    caller.apply(STRICT).await.unwrap();
}

// ---------------------------------------------------------------------------
// networkd and resolved
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_change_that_networkd_refuses_is_undone() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    fixture.keep_old().await;
    let (before, files) = (fixture.system.text("wlan0"), fixture.files());
    let caller = fixture.caller().await;

    let failure = Failure::AccessDenied("Access denied".into());
    fixture.system.state().reload_failures.push(failure);
    assert_eq!(
        message(caller.apply_dns(NEW).await),
        "systemd-networkd: org.freedesktop.DBus.Error.AccessDenied: Access denied"
    );
    assert_eq!(fixture.system.text("wlan0"), before);
    assert_eq!(fixture.files(), files);
    assert!(!fixture.is_on_trial());

    caller.apply_dns(NEW).await.unwrap();
}

/// The files are right again, but networkd uses the other ones until it loads them.
#[tokio::test]
async fn an_undone_change_that_networkd_has_not_loaded_is_loaded_later() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    fixture.keep_old().await;
    let (before, files) = (fixture.system.text("wlan0"), fixture.files());
    let caller = fixture.caller().await;
    caller.apply_dns(NEW).await.unwrap();

    let refuse = || {
        let failure = Failure::AccessDenied("Access denied".into());
        fixture.system.state().reload_failures.push(failure);
    };
    refuse();
    assert!(caller.helper.revert().await.is_err());
    // systemd starts the helper again after a failure.
    assert!(helper.ended().await.is_err());
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY, HOME_SWAP]);
    assert_eq!(fixture.dns(), ["149.112.112.112"]);

    // It keeps failing for as long as networkd does.
    refuse();
    let helper = fixture.launch(LIMITS).await;
    assert!(helper.ended().await.is_err());
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY, HOME_SWAP]);

    let _helper = fixture.start().await;
    assert_eq!(fixture.system.text("wlan0"), before);
    assert_eq!(fixture.files(), files);
}

/// Finding H7 of the audit. The recovery takes the profile out of use, and then cannot move what
/// is left of it out of the way.
#[tokio::test]
async fn a_recovery_that_fails_halfway_is_loaded() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    fixture.caller().await.apply_dns(NEW).await.unwrap();
    helper.crash(&fixture).await;
    let swap = fixture.block_swap();
    fs::write(swap.join("not-kept"), "").unwrap();
    fixture.system.take_log();

    let helper = fixture.start().await;
    assert_eq!(fixture.system.text("wlan0"), before);
    assert_eq!(
        fixture.system.take_log(),
        [
            "reload",
            "reset with wlan0=opportunistic eth0=opportunistic"
        ]
    );
    // The next helper finds what is left.
    assert_eq!(fixture.files(), [HOME_DIRECTORY, HOME_SWAP]);
    helper.crash(&fixture).await;
    fs::remove_dir_all(swap).unwrap();
    let _helper = fixture.start().await;
    assert_eq!(fixture.system.text("wlan0"), before);
    assert!(fixture.files().is_empty());
}

/// What the caller gets after a removal like the ones below, following what became of the profile.
fn left_after_removal() -> String {
    format!(
        "Some files of the profile are left: Cannot remove {HOME_SWAP}/directory: \
         Is a directory (os error 21)"
    )
}

/// Like the recovery above. The caller learns that the profile no longer applies.
#[tokio::test]
async fn a_removal_that_fails_halfway_is_loaded() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    fixture.keep_old().await;
    let swap = fixture.block_swap();
    let caller = fixture.caller().await;

    let told = format!("The profile no longer applies. {}", left_after_removal());
    let loaded = [
        "reload",
        "reset with wlan0=opportunistic eth0=opportunistic",
    ];
    // The second time, it is out of use from the start.
    for _ in 0..2 {
        let result = caller.helper.remove("wlan0", b"Home").await;
        assert_eq!(message(result), told);
        assert_eq!(fixture.system.text("wlan0"), before);
        assert_eq!(fixture.system.take_systemd_log(), loaded);
        assert_eq!(fixture.files(), [HOME_DIRECTORY, HOME_SWAP]);
    }

    // It does not get in the way of another profile.
    let cable = fixture.system.text("eth0");
    let ethernet = Change {
        interface: "eth0",
        ssid: &[],
        ..STRICT
    };
    caller.apply(ethernet).await.unwrap();
    assert_ne!(fixture.system.text("eth0"), cable);
    assert_eq!(
        message(caller.helper.remove("wlan0", b"Home").await),
        "Another change has not been kept or undone yet"
    );
    caller.helper.revert().await.unwrap();
    assert_eq!(fixture.system.text("eth0"), cable);
    assert_eq!(fixture.files(), [HOME_DIRECTORY, HOME_SWAP]);

    // The next helper cannot finish it either, and the one after that can.
    helper.crash(&fixture).await;
    let helper = fixture.start().await;
    assert_eq!(fixture.system.text("wlan0"), before);
    assert_eq!(fixture.files(), [HOME_DIRECTORY, HOME_SWAP]);
    helper.crash(&fixture).await;
    fs::remove_dir_all(swap).unwrap();
    let _helper = fixture.start().await;
    assert_eq!(fixture.system.text("wlan0"), before);
    assert!(fixture.files().is_empty());
}

#[tokio::test]
async fn a_removal_that_failed_halfway_can_be_finished_by_another() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    fixture.keep_old().await;
    let swap = fixture.block_swap();
    let caller = fixture.caller().await;
    assert!(caller.helper.remove("wlan0", b"Home").await.is_err());

    fs::remove_dir_all(swap).unwrap();
    caller.helper.remove("wlan0", b"Home").await.unwrap();
    assert_eq!(fixture.system.text("wlan0"), before);
    assert!(fixture.files().is_empty());
}

#[tokio::test]
async fn a_profile_that_cannot_be_taken_out_of_use_is_not_loaded() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    fixture.keep_old().await;
    let caller = fixture.caller().await;
    let directory = fixture.directories.path("run");
    let set_mode = |mode| fs::set_permissions(&directory, fs::Permissions::from_mode(mode));

    set_mode(0o555).unwrap();
    let result = caller.helper.remove("wlan0", b"Home").await;
    set_mode(0o755).unwrap();
    let told = format!("Cannot remove {HOME}: Permission denied (os error 13)");
    assert_eq!(message(result), told);
    assert!(fixture.system.take_systemd_log().is_empty());
    assert_eq!(fixture.dns(), ["9.9.9.9"]);
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY]);

    caller.helper.remove("wlan0", b"Home").await.unwrap();
    assert!(fixture.files().is_empty());
}

#[tokio::test]
async fn the_helper_starts_over_if_half_a_removal_cannot_be_loaded() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    fixture.keep_old().await;
    fixture.block_swap();
    let caller = fixture.caller().await;

    let failure = Failure::AccessDenied("Access denied".into());
    fixture.system.state().reload_failures.push(failure);
    let told = format!(
        "The profile may still apply: systemd-networkd: \
         org.freedesktop.DBus.Error.AccessDenied: Access denied. {}",
        left_after_removal()
    );
    let result = caller.helper.remove("wlan0", b"Home").await;
    assert_eq!(message(result), told);
    assert!(helper.ended().await.is_err());
    assert_eq!(fixture.dns(), ["9.9.9.9"]);

    let _helper = fixture.start().await;
    assert_eq!(fixture.system.text("wlan0"), before);
}

/// The change itself cannot be loaded, and neither can what was there before.
#[tokio::test]
async fn the_helper_starts_over_if_a_refused_change_cannot_be_undone() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    fixture.keep_old().await;
    let (before, files) = (fixture.system.text("wlan0"), fixture.files());
    let caller = fixture.caller().await;

    for _ in 0..2 {
        let failure = Failure::AccessDenied("Access denied".into());
        fixture.system.state().reload_failures.push(failure);
    }
    assert!(caller.apply_dns(NEW).await.is_err());
    assert!(helper.ended().await.is_err());
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY, HOME_SWAP]);

    fixture.system.take_log();
    let _helper = fixture.start().await;
    assert_eq!(fixture.system.take_log()[0], "reload");
    assert_eq!(fixture.system.text("wlan0"), before);
    assert_eq!(fixture.files(), files);
}

/// Nobody waits for an answer in these cases.
#[tokio::test]
async fn the_helper_starts_over_if_an_undo_without_revert_fails() {
    for end in [End::CallerLeaves, End::TimeRunsOut] {
        let fixture = Fixture::new().await;
        let trial = match end {
            End::TimeRunsOut => Duration::from_millis(300),
            _ => LIMITS.trial,
        };
        let helper = fixture.start_with(Limits { trial, ..LIMITS }).await;
        let before = fixture.system.text("wlan0");
        let caller = fixture.caller().await;
        caller.apply_dns(NEW).await.unwrap();

        let failure = Failure::AccessDenied("Access denied".into());
        fixture.system.state().reload_failures.push(failure);
        if let End::CallerLeaves = end {
            caller.leave().await;
        }
        assert!(helper.ended().await.is_err(), "{end:?}");
        assert_eq!(fixture.files(), [HOME_SWAP], "{end:?}");

        let _helper = fixture.start().await;
        assert_eq!(fixture.system.text("wlan0"), before, "{end:?}");
        assert!(fixture.files().is_empty(), "{end:?}");
    }
}

#[tokio::test]
async fn the_helper_starts_over_if_a_removal_cannot_be_loaded() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    fixture.keep_old().await;
    let caller = fixture.caller().await;

    let failure = Failure::AccessDenied("Access denied".into());
    fixture.system.state().reload_failures.push(failure);
    assert!(caller.helper.remove("wlan0", b"Home").await.is_err());
    assert!(helper.ended().await.is_err());
    assert_eq!(fixture.files(), [HOME_SWAP]);
    assert_eq!(fixture.dns(), ["9.9.9.9"]);

    let _helper = fixture.start().await;
    assert_eq!(fixture.system.text("wlan0"), before);
    assert!(fixture.files().is_empty());
}

/// Finding H6 of the audit. In these cases the helper ends right after its answer.
#[tokio::test]
async fn the_caller_learns_why_the_helper_has_to_start_over() {
    for (call, reloads) in [("Revert", 1), ("Remove", 1), ("Apply", 2)] {
        let fixture = Fixture::new().await;
        let helper = fixture.launch_process().await;
        fixture.keep_old().await;
        let caller = fixture.caller().await;
        if call == "Revert" {
            caller.apply_dns(NEW).await.unwrap();
        }

        for _ in 0..reloads {
            let failure = Failure::AccessDenied("Access denied".into());
            fixture.system.state().reload_failures.push(failure);
        }
        let result = match call {
            "Revert" => caller.helper.revert().await,
            "Remove" => caller.helper.remove("wlan0", b"Home").await,
            _ => caller.apply_dns(NEW).await,
        };
        let (name, text) = error(result);
        assert_eq!(name, "org.freedesktop.DBus.Error.Failed", "{call}");
        let expected = "systemd-networkd: org.freedesktop.DBus.Error.AccessDenied: Access denied";
        assert_eq!(text, expected, "{call}");
        assert!(helper.join().unwrap().is_err(), "{call}");
    }
}

/// The time limits of the calls to networkd and resolved.
#[tokio::test]
async fn a_service_that_hangs_does_not_stop_the_helper() {
    let limits = Limits {
        answer: Duration::from_millis(300),
        ..LIMITS
    };
    for (stuck, service, can_be_undone) in [
        (Stuck::DescribeLink, "systemd-networkd", true),
        // The undo needs it as well.
        (Stuck::Reload, "systemd-networkd", false),
        (Stuck::ResolvedMode, "systemd-resolved", true),
    ] {
        let fixture = Fixture::new().await;
        let helper = fixture.start_with(limits).await;
        let before = fixture.system.text("wlan0");
        let caller = fixture.caller().await;
        fixture.system.state().stuck = Some(stuck);

        let expected = format!("{service} did not finish in time");
        let result = tokio::time::timeout(CALL_TIMEOUT, caller.apply(STRICT)).await;
        assert_eq!(message(result.expect("an answer")), expected);
        if can_be_undone {
            assert!(fixture.files().is_empty());
        } else {
            assert_eq!(helper.ended().await.unwrap_err().to_string(), expected);
            fixture.system.state().stuck = None;
            fixture.start().await;
        }
        assert_eq!(fixture.system.text("wlan0"), before);
    }
}

/// They need no authorization, so nothing limits how many of them wait for the worker.
#[tokio::test]
async fn a_thousand_calls_that_pile_up_are_all_answered() {
    let limits = Limits {
        answer: Duration::from_millis(1000),
        ..LIMITS
    };
    let fixture = Fixture::new().await;
    let _helper = fixture.start_with(limits).await;
    let caller = fixture.caller().await;
    // The bus allows 128 unanswered calls per connection.
    let mut others = Vec::new();
    for _ in 0..10 {
        others.push(fixture.caller().await);
    }
    fixture.system.state().stuck = Some(Stuck::DescribeLink);

    let blocked = caller.apply(STRICT);
    let waiting = async {
        wait_until(|| async { !fixture.system.take_log().is_empty() }).await;
        let calls = others
            .iter()
            .flat_map(|other| (0..100).map(|_| other.helper.revert()));
        futures_util::future::join_all(calls).await
    };
    let both = tokio::time::timeout(CALL_TIMEOUT, async { tokio::join!(blocked, waiting) });
    let (blocked, answers) = both.await.expect("answers");

    assert_eq!(message(blocked), "systemd-networkd did not finish in time");
    assert_eq!(answers.len(), 1000);
    for answer in answers {
        assert_eq!(message(answer), NO_TRIAL);
    }
    fixture.system.state().stuck = None;
    caller.apply_dns(NEW).await.unwrap();
    caller.helper.keep().await.unwrap();
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
}

#[tokio::test]
async fn another_reload_is_waited_for() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    for _ in 0..2 {
        let failure = Failure::AlreadyReloading("Already reloading.".into());
        fixture.system.state().reload_failures.push(failure);
    }

    caller.apply_dns(NEW).await.unwrap();
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
}

#[tokio::test]
async fn without_networkd_nothing_can_be_applied_but_a_change_can_be_undone() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    caller.apply_dns(NEW).await.unwrap();

    fixture.networkd.clone().close().await.unwrap();
    // When networkd starts, it reads the files as they are then.
    caller.helper.revert().await.unwrap();
    assert!(fixture.files().is_empty());
    assert_eq!(
        message(caller.apply_dns(NEW).await),
        "systemd-networkd is not running"
    );
}

/// Somebody has stopped it, and a change is undone after that.
#[tokio::test]
async fn networkd_is_not_started_to_load_the_files() {
    let networkd = "org.freedesktop.network1";
    let fixture = Fixture::on(PrivateBus::start_with_activation(networkd)).await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    caller.apply_dns(NEW).await.unwrap();

    fixture.networkd.clone().close().await.unwrap();
    caller.helper.revert().await.unwrap();
    assert!(fixture.files().is_empty());
    assert_eq!(fixture.bus.activations(), "");

    // The bus does start it for a call to its name, or this test would prove nothing.
    let peer = Some("org.freedesktop.DBus.Peer");
    let call = caller
        .connection
        .call_method(Some(networkd), "/", peer, "Ping", &());
    assert!(call.await.is_err());
    assert_eq!(fixture.bus.activations(), format!("{networkd}\n"));
}

/// Finding S7 of the audit: resolved goes on using plain DNS with servers it knows.
#[tokio::test]
async fn resolved_starts_over_once_it_has_the_new_mode() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    let calls = || fixture.system.take_systemd_log();

    caller.apply(STRICT).await.unwrap();
    let strict = ["reload", "reset with wlan0=yes eth0=opportunistic"];
    assert_eq!(calls(), strict);
    caller.helper.keep().await.unwrap();
    assert!(calls().is_empty());

    // Also on the way back, however that comes about.
    let off = Change {
        dns_over_tls: 1,
        ..STRICT
    };
    let is_off = ["reload", "reset with wlan0=no eth0=opportunistic"];
    caller.apply(off).await.unwrap();
    assert_eq!(calls(), is_off);
    caller.helper.revert().await.unwrap();
    assert_eq!(calls(), strict);

    // Without a mode of its own, the link gets the global one.
    caller.helper.remove("wlan0", b"Home").await.unwrap();
    let default = [
        "reload",
        "reset with wlan0=opportunistic eth0=opportunistic",
    ];
    assert_eq!(calls(), default);
}

/// As when netui applies a profile before it joins the network. resolved has no servers for the
/// link yet, and would otherwise have to try again with those of all other links.
#[tokio::test]
async fn resolved_does_not_start_over_for_a_link_without_carrier() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    fixture.system.part();

    caller.apply(STRICT).await.unwrap();
    assert_eq!(fixture.system.take_systemd_log(), ["reload"]);
    caller.helper.revert().await.unwrap();
    assert_eq!(fixture.system.take_systemd_log(), ["reload"]);
}

#[tokio::test]
async fn resolved_starts_over_after_a_crash() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let caller = fixture.caller().await;
    caller.apply(STRICT).await.unwrap();
    caller.helper.keep().await.unwrap();
    let off = Change {
        dns_over_tls: 1,
        ..STRICT
    };
    caller.apply(off).await.unwrap();
    helper.crash(&fixture).await;
    fixture.system.take_log();

    let _helper = fixture.start().await;
    assert_eq!(
        fixture.system.take_log(),
        ["reload", "reset with wlan0=yes eth0=opportunistic"]
    );
}

#[tokio::test]
async fn a_change_is_undone_if_resolved_would_go_on_without_tls() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    fixture.system.state().reset_failures = 1;
    assert_eq!(message(caller.apply(STRICT).await), RESET_REFUSED);
    assert!(fixture.files().is_empty());
}

const RESET_REFUSED: &str =
    "systemd-resolved: org.freedesktop.DBus.Error.AccessDenied: Access denied";

/// The way back to "Home" with DoT set to strict, after another profile was in use.
async fn strict_with_off_on_trial(fixture: &Fixture) -> Caller {
    let caller = fixture.caller().await;
    caller.apply(STRICT).await.unwrap();
    caller.helper.keep().await.unwrap();
    let off = Change {
        dns_over_tls: 1,
        ..STRICT
    };
    caller.apply(off).await.unwrap();
    fixture.system.take_log();
    caller
}

/// Otherwise the caller would believe that queries are encrypted again.
#[tokio::test]
async fn the_caller_is_told_if_resolved_does_not_start_over_after_going_back() {
    let told = format!(
        "The previous settings of wlan0 are back, but DNS queries may stay unencrypted: \
         {RESET_REFUSED}"
    );
    let limits = Limits {
        idle: Duration::from_millis(300),
        ..LIMITS
    };
    for is_removal in [false, true] {
        let fixture = Fixture::new().await;
        let helper = fixture.start_with(limits).await;
        let caller = strict_with_off_on_trial(&fixture).await;
        if is_removal {
            caller.helper.keep().await.unwrap();
        }

        fixture.system.state().reset_failures = 1;
        let result = if is_removal {
            caller.helper.remove("wlan0", b"Home").await
        } else {
            caller.helper.revert().await
        };
        assert_eq!(message(result), told, "removal: {is_removal}");
        assert!(!fixture.is_on_trial());
        assert!(fixture.files().contains(&HOME_SWAP.into()));

        // The helper goes on, and tries again before it ends.
        assert_eq!(message(caller.helper.keep().await), NO_TRIAL);
        assert_eq!(fixture.system.take_systemd_log(), ["reload"]);
        helper.ended().await.unwrap();
        let mode = if is_removal { "opportunistic" } else { "yes" };
        let reset = format!("reset with wlan0={mode} eth0=opportunistic");
        assert_eq!(fixture.system.take_log(), ["reload", &reset]);
        assert!(!fixture.files().contains(&HOME_SWAP.into()));
    }
}

#[tokio::test]
async fn the_caller_is_told_if_resolved_does_not_start_over_after_half_a_removal() {
    let fixture = Fixture::new().await;
    let limits = Limits {
        idle: Duration::from_millis(300),
        ..LIMITS
    };
    let helper = fixture.start_with(limits).await;
    let caller = strict_with_off_on_trial(&fixture).await;
    caller.helper.keep().await.unwrap();
    fixture.block_swap();

    fixture.system.state().reset_failures = 1;
    let told = format!(
        "The previous settings of wlan0 are back, but DNS queries may stay unencrypted: \
         {RESET_REFUSED}. {}",
        left_after_removal()
    );
    let result = caller.helper.remove("wlan0", b"Home").await;
    assert_eq!(message(result), told);

    // The helper goes on, and tries again before it ends.
    assert_eq!(message(caller.helper.keep().await), NO_TRIAL);
    assert_eq!(fixture.system.take_systemd_log(), ["reload"]);
    helper.ended().await.unwrap();
    let reset = "reset with wlan0=opportunistic eth0=opportunistic";
    assert_eq!(fixture.system.take_log(), ["reload", reset]);
}

/// As long as resolved refuses, systemd has to start the helper again and again.
#[tokio::test]
async fn a_reset_that_keeps_failing_is_not_forgotten() {
    let fixture = Fixture::new().await;
    let limits = Limits {
        idle: Duration::from_millis(300),
        ..LIMITS
    };
    let helper = fixture.start_with(limits).await;
    let caller = strict_with_off_on_trial(&fixture).await;
    fixture.system.state().reset_failures = usize::MAX;
    assert!(caller.helper.revert().await.is_err());
    assert!(helper.ended().await.is_err());

    // The next one takes calls all the same.
    let helper = fixture.start_with(limits).await;
    assert!(helper.ended().await.is_err());
    assert!(fixture.files().contains(&HOME_SWAP.into()));

    fixture.system.state().reset_failures = 0;
    fixture.system.take_log();
    let _helper = fixture.start().await;
    let expected = ["reload", "reset with wlan0=yes eth0=opportunistic"];
    assert_eq!(fixture.system.take_log(), expected);
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY]);
}

#[tokio::test]
async fn a_crash_before_resolved_starts_over_does_not_lose_that() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let caller = strict_with_off_on_trial(&fixture).await;

    fixture.system.state().stuck = Some(Stuck::ResolvedMode);
    let revert = tokio::spawn(async move { caller.helper.revert().await });
    // networkd has loaded the files, and the helper waits for resolved.
    wait_until(|| async { fixture.system.text("wlan0").ends_with("DNSOverTLS=yes\n") }).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.system.take_log(), ["reload"]);
    helper.crash(&fixture).await;
    assert!(revert.await.unwrap().is_err());
    fixture.system.state().stuck = None;

    let _helper = fixture.start().await;
    let expected = ["reload", "reset with wlan0=yes eth0=opportunistic"];
    assert_eq!(fixture.system.take_log(), expected);
    assert_eq!(fixture.files(), [HOME, HOME_DIRECTORY]);
}

#[tokio::test]
async fn a_change_can_be_undone_when_its_interface_is_gone() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    caller.apply(STRICT).await.unwrap();
    fixture.system.unplug();
    caller.helper.revert().await.unwrap();
    assert!(fixture.files().is_empty());
}

#[tokio::test]
async fn resolved_is_not_needed() {
    let fixture = Fixture::new().await;
    fixture.resolved.clone().close().await.unwrap();
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    caller.apply_dns(NEW).await.unwrap();
    caller.helper.keep().await.unwrap();
    caller.helper.remove("wlan0", b"Home").await.unwrap();
}

// ---------------------------------------------------------------------------
// Starting and ending
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_helper_ends_when_there_is_nothing_to_do() {
    let fixture = Fixture::new().await;
    let limits = Limits {
        idle: Duration::from_millis(300),
        ..LIMITS
    };
    let helper = fixture.start_with(limits).await;
    let caller = fixture.caller().await;

    // Neither while a change is on trial, nor while polkit is asking.
    caller.apply_dns(NEW).await.unwrap();
    tokio::time::sleep(limits.idle * 3).await;
    assert!(fixture.is_on_trial());
    caller.helper.keep().await.unwrap();
    fixture.system.state().answer = Answer::Waits;
    let asking = tokio::spawn(async move { caller.apply_dns(OLD).await });
    tokio::time::sleep(limits.idle * 3).await;
    assert!(fixture.is_running().await && !asking.is_finished());
    fixture.system.state().answer = Answer::No;
    assert!(asking.await.unwrap().is_err());

    helper.ended().await.unwrap();
    assert!(!fixture.is_running().await);
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
}

/// Such as one that somebody starts by hand.
#[tokio::test]
async fn a_second_helper_does_not_touch_the_change_of_the_first() {
    let fixture = Fixture::new().await;
    let _first = fixture.start().await;
    let caller = fixture.caller().await;
    caller.apply_dns(NEW).await.unwrap();
    fixture.system.take_log();

    let second = fixture.launch(LIMITS).await;
    let error = second.ended().await.unwrap_err();
    assert_eq!(error.to_string(), "netui-helper is already running");
    assert!(fixture.system.take_log().is_empty());
    assert!(fixture.is_on_trial());

    // By default, zbus asks to replace the owner.
    let other = fixture.bus.connect().await;
    let result = other.request_name(NAME).await;
    assert!(matches!(result, Err(zbus::Error::NameTaken)));
    caller.helper.keep().await.unwrap();
    assert_eq!(fixture.dns(), ["149.112.112.112"]);
}

/// The call that starts the helper is there before the recovery is over.
#[tokio::test]
async fn calls_wait_for_the_recovery() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    let before = fixture.system.text("wlan0");
    fixture.caller().await.apply_dns(NEW).await.unwrap();
    helper.crash(&fixture).await;

    fixture.system.state().stuck = Some(Stuck::Reload);
    let _helper = fixture.launch(LIMITS).await;
    wait_until(|| fixture.is_running()).await;
    let caller = fixture.caller().await;
    let calls = tokio::spawn(async move {
        caller.apply(STRICT).await.unwrap();
        caller.helper.revert().await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!calls.is_finished());
    fixture.system.state().stuck = None;
    calls.await.unwrap();
    assert_eq!(fixture.system.text("wlan0"), before);
}

#[tokio::test]
async fn the_helper_needs_its_directory() {
    let fixture = Fixture::new().await;
    fs::remove_dir(fixture.directories.path("run")).unwrap();
    let helper = fixture.launch(LIMITS).await;
    let error = helper.ended().await.unwrap_err();
    assert!(
        error
            .to_string()
            .ends_with("No such file or directory (os error 2)")
    );
    assert!(!fixture.is_running().await);
}

/// The name tells a caller that it can try again. Nobody has to compare the text.
#[track_caller]
fn assert_stopping(result: zbus::Result<()>) {
    let text = "The helper is stopping. Try again";
    assert_eq!(error(result), (STOPPING.into(), text.into()));
}

/// systemd stops the helper as soon as it gives up its name, so nothing can be done any more
/// for a call that arrives just before that.
#[tokio::test]
async fn a_call_that_arrives_as_the_helper_ends_is_not_carried_out() {
    for is_stopped in [false, true] {
        let fixture = Fixture::new().await;
        let limits = Limits {
            idle: Duration::from_millis(300),
            ..LIMITS
        };
        let helper = fixture.start_with(limits).await;
        let before = fixture.system.text("wlan0");
        let callers = [fixture.caller().await, fixture.caller().await];
        fixture.system.take_log();

        let (first, second, ()) = tokio::join!(
            callers[0].apply_dns(NEW),
            callers[1].helper.remove("wlan0", b"Home"),
            async {
                // The calls are sent by now. The bus passes them on while the helper is held up
                // here, together with the whole test, until it has a reason to end.
                std::thread::sleep(limits.idle * 2);
                if is_stopped {
                    helper.stop.send(()).unwrap();
                }
            }
        );
        assert_stopping(first);
        assert_stopping(second);

        let stop = oneshot::channel().0;
        RunningHelper { stop, ..helper }.ended().await.unwrap();
        let log = fixture.system.take_log();
        assert!(!log.contains(&"reload".into()), "{log:?}");
        assert!(fixture.files().is_empty());
        assert_eq!(fixture.system.text("wlan0"), before);
    }
}

#[tokio::test]
async fn a_call_that_waits_for_a_password_is_answered_when_the_helper_is_stopped() {
    let fixture = Fixture::new().await;
    let helper = fixture.start().await;
    fixture.keep_old().await;
    let (before, files) = (fixture.system.text("wlan0"), fixture.files());
    let (changes, removes) = (fixture.caller().await, fixture.caller().await);
    fixture.system.state().answer = Answer::Waits;
    let apply = tokio::spawn(async move { changes.apply_dns(NEW).await });
    let remove = tokio::spawn(async move { removes.helper.remove("wlan0", b"Home").await });
    wait_until(|| async { fixture.system.state().questions.len() == 2 }).await;

    helper.stop.send(()).unwrap();
    let stop = oneshot::channel().0;
    RunningHelper { stop, ..helper }.ended().await.unwrap();
    assert_stopping(apply.await.unwrap());
    assert_stopping(remove.await.unwrap());

    // The questions are off the screen, and a password has no effect any more.
    assert!(fixture.system.state().questions.is_empty());
    fixture.system.state().answer = Answer::Yes;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!fixture.system.take_log().contains(&"reload".into()));
    assert_eq!(fixture.system.text("wlan0"), before);
    assert_eq!(fixture.files(), files);
}

/// Any user may send a message to the helper. It has to go on answering its callers, and asking
/// polkit, networkd and resolved, whatever the header of that message has in it (S9).
#[tokio::test]
async fn a_message_with_an_unknown_header_does_not_cut_the_helper_off() {
    for unknown in [Unknown::Field, Unknown::Flag] {
        let fixture = Fixture::on(PrivateBus::start_broker().await).await;
        let helper = fixture.start().await;
        let before = fixture.system.text("wlan0");
        let caller = fixture.caller().await;
        caller.apply_dns(NEW).await.unwrap();

        let mut attacker = Attacker::connect(&fixture.bus);
        attacker.send(unknown, NAME);
        attacker.send(unknown, helper.polkit_connection.unique_name().unwrap());

        // The change on trial is still there, and the helper has not started over.
        assert_eq!(fixture.dns(), ["149.112.112.112"], "{unknown:?}");
        caller.helper.revert().await.unwrap();
        assert_eq!(fixture.system.text("wlan0"), before, "{unknown:?}");
        caller.apply_dns(OLD).await.unwrap();
        caller.helper.keep().await.unwrap();
        assert_eq!(fixture.dns(), ["9.9.9.9"], "{unknown:?}");

        helper.stop.send(()).unwrap();
        let stop = oneshot::channel().0;
        RunningHelper { stop, ..helper }.ended().await.unwrap();
    }
}

/// zbus itself answers these, before the helper sees them.
#[tokio::test]
async fn arguments_of_the_wrong_type_are_invalid() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let connection = fixture.bus.connect().await;

    // The name of the network has to be an array of bytes.
    let arguments = ("wlan0", "Home");
    let call = connection.call_method(Some(NAME), PATH, Some(NAME), "Remove", &arguments);

    let (name, message) = error(call.await.map(drop));
    assert_eq!(name, "org.freedesktop.DBus.Error.InvalidArgs");
    assert_eq!(message, "Signature mismatch: got `(ss)`, expected `(say)`");
}
