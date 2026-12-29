//! The files in `dist/` say the same as the program, and the bus policy does what it should.
//!
//! In the Nix build, `dist/` is empty, so the tests read the files when they run, and check
//! nothing if there is not one of them. The flake check `dist-files` has them.

use std::{fs, path::PathBuf};

use zbus::{Connection, connection::Builder, fdo, interface, names::BusName};

use super::{
    NAME, PATH,
    daemon::{CALL_TIMEOUT, PrivateBus, new_directory},
};
use crate::service::polkit::ACTION;

const MAIN: &str = include_str!("../../main.rs");
const UNIT: &str = "netui-helper.service";

/// The rules of the system bus that matter here, as in its `system.conf`: nobody may own a name
/// or call anyone but the bus. The last rule that fits counts, so they replace those of
/// [`PrivateBus`].
const REFUSE_BY_DEFAULT: &str = "<policy context=\"default\">\
     <deny own=\"*\"/>\
     <deny send_type=\"method_call\"/>\
     <allow send_destination=\"org.freedesktop.DBus\"/>\
     </policy>";

/// A file in `dist/`, or `None` if there are none at all.
fn dist(file: &str) -> Option<String> {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dist");
    let is_empty = fs::read_dir(&directory).map_or(true, |mut files| files.next().is_none());
    if is_empty {
        eprintln!("there are no files in dist/, so nothing was checked");
        return None;
    }
    let path = directory.join(file);
    Some(fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display())))
}

/// The values of `key` in one section of a unit or an activation file.
fn values<'a>(text: &'a str, section: &str, key: &str) -> Vec<&'a str> {
    let mut current = "";
    let mut found = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[') {
            current = name.trim_end_matches(']');
        } else if current == section
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == key
        {
            found.push(value.trim());
        }
    }
    found
}

/// What stands between `before` and `after`, wherever that is in the text.
fn between<'a>(text: &'a str, before: &str, after: &str) -> Vec<&'a str> {
    text.split(before)
        .skip(1)
        .map(|rest| rest.split_once(after).expect(after).0)
        .collect()
}

#[test]
fn the_installed_files_have_the_names_of_the_program() {
    let Some(unit) = dist(UNIT) else { return };
    // These have to be called what they are about. The bus looks for the first one that way.
    let activation = dist(&format!("{NAME}.service")).unwrap();
    let bus_policy = dist(&format!("{NAME}.conf")).unwrap();
    let polkit_policy = dist(&format!("{NAME}.policy")).unwrap();
    let installer = dist("install.sh").unwrap();

    assert_eq!(values(&unit, "Service", "Type"), ["dbus"]);
    assert_eq!(values(&unit, "Service", "BusName"), [NAME]);
    assert_eq!(values(&activation, "D-BUS Service", "Name"), [NAME]);
    assert_eq!(values(&activation, "D-BUS Service", "User"), ["root"]);
    assert_eq!(
        values(&activation, "D-BUS Service", "SystemdService"),
        [UNIT]
    );

    assert_eq!(between(&bus_policy, " own=\"", "\""), [NAME]);
    assert_eq!(between(&bus_policy, " send_destination=\"", "\""), [NAME]);
    assert_eq!(between(&bus_policy, " send_interface=\"", "\""), [NAME]);
    assert_eq!(between(&polkit_policy, "<action id=\"", "\""), [ACTION]);

    let program = between(&installer, "\nprogram=$destdir", "\n");
    assert_eq!(values(&unit, "Service", "ExecStart"), program);
    let netui = between(MAIN, "const NETUI: &str = \"/run/", "\"");
    assert_eq!(values(&unit, "Service", "RuntimeDirectory"), netui);
}

#[test]
fn the_unit_has_the_lines_that_the_helper_depends_on() {
    let Some(unit) = dist(UNIT) else { return };
    for (section, key, value) in [
        // The next start finishes what this one could not undo, however often that takes.
        ("Service", "Restart", "on-failure"),
        ("Unit", "StartLimitIntervalSec", "0"),
        // Kept profiles outlive the helper, and networkd can read them.
        ("Service", "RuntimeDirectoryPreserve", "yes"),
        ("Service", "RuntimeDirectoryMode", "0755"),
        ("Service", "UMask", "0022"),
    ] {
        assert_eq!(values(&unit, section, key), [value], "{key}=");
    }
    // It takes openat2 away.
    let restricted = values(&unit, "Service", "RestrictSUIDSGID");
    assert!(restricted.iter().all(|value| *value == "no"));
}

#[test]
fn polkit_asks_for_an_administrator() {
    let Some(policy) = dist(&format!("{NAME}.policy")) else {
        return;
    };
    for (who, answer) in [
        ("any", "auth_admin"),
        ("inactive", "auth_admin"),
        ("active", "auth_admin_keep"),
    ] {
        let found = between(
            &policy,
            &format!("<allow_{who}>"),
            &format!("</allow_{who}>"),
        );
        assert_eq!(found, [answer], "allow_{who}");
    }
}

/// Stands for the helper.
struct Owner;

#[interface(name = "dev.valentinus.netui1")]
impl Owner {
    fn keep(&self) {}
}

/// A bus that refuses by default and includes this bus policy.
fn bus_with(policy: &str) -> PrivateBus {
    let directory = new_directory();
    let file = directory.join("policy.conf");
    fs::write(&file, policy).unwrap();
    let include = format!("{REFUSE_BY_DEFAULT}<include>{}</include>", file.display());
    PrivateBus::start_in(directory, &include)
}

async fn own(bus: &PrivateBus, name: &'static str) -> zbus::Result<Connection> {
    Builder::address(bus.address.as_str())
        .method_timeout(CALL_TIMEOUT)
        .serve_at(PATH, Owner)
        .name(name)
        .build()
        .await
}

fn is_denied<T: std::fmt::Debug>(result: zbus::Result<T>) -> bool {
    match result {
        Err(zbus::Error::MethodError(name, ..)) => {
            name.as_str() == "org.freedesktop.DBus.Error.AccessDenied"
        }
        Err(zbus::Error::FDO(error)) => matches!(*error, fdo::Error::AccessDenied(_)),
        _ => false,
    }
}

#[tokio::test]
async fn only_root_can_be_the_helper() {
    let Some(policy) = dist(&format!("{NAME}.conf")) else {
        return;
    };
    assert!(!rustix::process::getuid().is_root());
    let bus = bus_with(&policy);
    assert!(is_denied(own(&bus, NAME).await));
}

#[tokio::test]
async fn others_can_only_call_the_interface_of_the_helper() {
    let Some(policy) = dist(&format!("{NAME}.conf")) else {
        return;
    };
    let root = "user=\"root\"";
    assert_eq!(policy.matches(root).count(), 1);
    // This user in place of root.
    let user = format!("user=\"{}\"", rustix::process::getuid().as_raw());
    let bus = bus_with(&policy.replace(root, &user));

    let helper = own(&bus, NAME).await.unwrap();
    assert!(is_denied(own(&bus, "dev.valentinus.netui2").await));

    let caller = bus.connect().await;
    let call = async |to: BusName<'_>, interface: Option<&str>, method: &str| {
        caller
            .call_method(Some(to), PATH, interface, method, &())
            .await
    };
    let name = || BusName::try_from(NAME).unwrap();
    call(name(), Some(NAME), "Keep").await.unwrap();
    for (interface, method) in [
        (Some("org.freedesktop.DBus.Peer"), "Ping"),
        (Some("org.freedesktop.DBus.Introspectable"), "Introspect"),
        (None, "Keep"),
    ] {
        let answer = call(name(), interface, method).await;
        assert!(is_denied(answer), "{interface:?} {method}");
    }

    // The policy is about the helper, and not about everyone who has its interface.
    let other = bus.connect().await;
    let other = other.unique_name().unwrap().clone();
    assert!(is_denied(call(other.into(), Some(NAME), "Keep").await));
    drop(helper);
}
