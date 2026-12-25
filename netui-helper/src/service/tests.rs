//! The service on a private bus, with mocks of everything that it calls.

#[path = "../../../src/behavior_tests/mock_bus/daemon.rs"]
mod daemon;
mod mocks;

use std::{fs, future::Future, time::Duration};

use tokio::{sync::oneshot, task::JoinHandle};
use zbus::{Connection, fdo::DBusProxy, names::BusName, proxy};

use super::{Error, Limits, NAME, PATH, run};
use crate::test_directories::TestDirectories;
use daemon::{CALL_TIMEOUT, PrivateBus};
use mocks::{Answer, Failure, System};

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

const LIMITS: Limits = Limits {
    answer: Duration::from_secs(5),
    authorize: Duration::from_secs(5),
    trial: Duration::from_secs(60),
    idle: Duration::from_secs(60),
};

impl Fixture {
    /// `wlan0` is connected to "Home".
    async fn new() -> Self {
        let bus = PrivateBus::start();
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
        helper
    }

    /// Does not wait until the helper can be called.
    async fn launch(&self, limits: Limits) -> RunningHelper {
        let connection = self.bus.connect().await;
        let (stop, stopped) = oneshot::channel();
        let service = run(
            connection.clone(),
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
            stop,
        }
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
        wait_until(|| async { !fixture.is_running().await }).await;
    }

    /// What `run` returned.
    async fn ended(self) -> Result<(), Error> {
        let result = tokio::time::timeout(CALL_TIMEOUT, self.task).await;
        let result = result.expect("the helper is still running").unwrap();
        // The process ends, and with it the connection.
        self.connection.close().await.unwrap();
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
    match result {
        Err(zbus::Error::MethodError(name, message, _)) => {
            (name.to_string(), message.unwrap_or_default())
        }
        other => panic!("not an error reply: {other:?}"),
    }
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
            // Nobody can call the next one before it is done.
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
    let nothing = "There is no change of yours to keep or undo";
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

/// Finding S7 of the audit: resolved goes on using plain DNS with servers it knows.
#[tokio::test]
async fn resolved_starts_over_once_it_has_the_new_mode() {
    let fixture = Fixture::new().await;
    let _helper = fixture.start().await;
    let caller = fixture.caller().await;
    let calls = || {
        let mut log = fixture.system.take_log();
        log.retain(|entry| !entry.starts_with("system-bus-name"));
        log
    };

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
    fixture.system.state().refuses_reset = true;
    assert_eq!(
        message(caller.apply(STRICT).await),
        "systemd-resolved: org.freedesktop.DBus.Error.AccessDenied: Access denied"
    );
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
