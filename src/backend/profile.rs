//! Whether a link really uses its profile, and whether that has any effect.
//!
//! That the helper has applied a profile only means that networkd has loaded it. The user is
//! asked to keep it once networkd and resolved report the same settings.

use std::{
    ffi::OsStr,
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use netui_helper::{DnsOverTlsMode, Link, Profile, store};
use tokio::time::{Instant, sleep, timeout_at};

use super::{
    BackendError,
    bus::{Bus, within},
    networkd::{LinkReader, LinkSetup, NETWORKD},
    resolved::{Difference, DnsLink, RESOLVED, ServerMemory, find_bypass},
};

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Waits until `link` uses `profile`, and fails if it does not. Returns what the user should
/// know nevertheless: each item is a reason to doubt that the profile does what it is for.
///
/// This is only true when it returns. Check [`require_in_use`] and [`doubt_now`] before saying so
/// later.
///
/// `memory` is of the link before it joined the network.
pub async fn confirm(
    bus: &Bus,
    link: &Link,
    profile: &Profile,
    memory: &ServerMemory,
) -> Result<Vec<String>, BackendError> {
    let interface = link.interface().as_str();
    let deadline = Instant::now() + bus.timeouts.check;
    wait_until_in_use(bus, link, profile, deadline).await?;

    let mut doubts = Vec::new();
    if let Some(address) = profile.address
        && !is_answered(bus, interface, address.gateway(), deadline).await
    {
        doubts.push(format!("Gateway {} does not answer", address.gateway()));
    }
    if profile.dns_over_tls == DnsOverTlsMode::Strict {
        // This can ask for a password. The limit is that of the question that follows, so that
        // both are over before the helper undoes the profile.
        let encrypted = within(RESOLVED, bus.timeouts.keep, async {
            let link = DnsLink::open(bus, interface).await?;
            link.require_encrypted_lookups(bus, interface, memory, bus.timeouts.call)
                .await
        });
        if let Err(error) = encrypted.await {
            doubts.push(format!("DoT not confirmed: {error}"));
        }
    } else {
        let patience = bus.timeouts.call;
        doubts.extend(doubt_about_lookups(bus, interface, profile, patience).await);
    }
    // All of that can have taken a while.
    require_in_use(bus, link, profile).await?;
    Ok(doubts)
}

/// Fails unless `link` uses `profile` right now.
pub async fn require_in_use(bus: &Bus, link: &Link, profile: &Profile) -> Result<(), BackendError> {
    let interface = link.interface().as_str();
    let networkd = LinkReader::open(bus, interface).await?;
    let resolved = DnsLink::open(bus, interface).await?;
    match difference(&networkd, &resolved, link, profile).await? {
        None => Ok(()),
        Some(different) => Err(BackendError::ProfileNotInUse(different)),
    }
}

/// Why the DNS settings in `profile` may have no effect right now. For a profile that nothing
/// spoke against before the user was asked. Neither waits for anything nor asks for a password.
pub async fn doubt_now(bus: &Bus, interface: &str, profile: &Profile) -> Option<String> {
    let patience = Duration::ZERO;
    if profile.dns_over_tls != DnsOverTlsMode::Strict {
        return doubt_about_lookups(bus, interface, profile, patience).await;
    }
    let encrypted = async {
        let link = DnsLink::open(bus, interface).await?;
        // It was made to start over if there was a need for that.
        let memory = ServerMemory::Empty;
        link.require_encrypted_lookups(bus, interface, &memory, patience)
            .await
    };
    let error = encrypted.await.err()?;
    Some(format!("DoT not confirmed: {error}"))
}

/// Whether the DNS settings in `profile` have an effect, if there are any. For
/// [`DnsOverTlsMode::Strict`], [`DnsLink::require_encrypted_lookups`] looks at this and more.
/// The link has until `patience` is over to get a DNS server.
pub async fn doubt_about_lookups(
    bus: &Bus,
    interface: &str,
    profile: &Profile,
    patience: Duration,
) -> Option<String> {
    let has_servers = !profile.dns_servers.as_slice().is_empty();
    let has_mode = profile.dns_over_tls != DnsOverTlsMode::Default;
    let what = match (has_servers, has_mode) {
        (true, true) => "DNS servers and DoT mode",
        (true, false) => "DNS servers",
        (false, true) => "DoT mode",
        (false, false) => return None,
    };
    let bypass = find_bypass(bus, interface, patience);
    match within(RESOLVED, bus.timeouts.keep, bypass).await {
        Ok(None) => None,
        Ok(Some(reason)) => Some(format!("No effect: {what} of {interface}. {reason}")),
        Err(error) => Some(format!(
            "Not confirmed that lookups go to {interface}: {error}"
        )),
    }
}

async fn wait_until_in_use(
    bus: &Bus,
    link: &Link,
    profile: &Profile,
    deadline: Instant,
) -> Result<(), BackendError> {
    let interface = link.interface().as_str();
    let mut different = format!("{NETWORKD} did not say what it uses");
    let settled = timeout_at(deadline, async {
        let networkd = LinkReader::open(bus, interface).await?;
        let resolved = DnsLink::open(bus, interface).await?;
        let mut same_since = None;
        loop {
            match difference(&networkd, &resolved, link, profile).await {
                Ok(None) => {
                    let since: &mut Instant = same_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= bus.timeouts.settle {
                        return Ok(());
                    }
                }
                Ok(Some(found)) => {
                    same_since = None;
                    different = found;
                }
                Err(error) => {
                    same_since = None;
                    different = error.to_string();
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await;
    settled.unwrap_or(Err(BackendError::ProfileNotInUse(different)))
}

/// How the settings in use differ from `profile`, if they do. Settings that the profile leaves
/// alone are not looked at.
async fn difference(
    networkd: &LinkReader,
    resolved: &DnsLink,
    link: &Link,
    profile: &Profile,
) -> Result<Option<String>, BackendError> {
    let setup = networkd.read().await?;
    let Some(file) = &setup.file else {
        return Ok(Some(format!(
            "{NETWORKD} does not manage {}",
            link.interface().as_str()
        )));
    };
    if file.file_name() != Some(OsStr::new(&store::file_name(link))) {
        let file = file.display();
        return Ok(Some(format!("{NETWORKD} uses {file} instead")));
    }
    if let Some(address) = profile.address {
        let (ip, prefix, gateway) = (address.address(), address.prefix(), address.gateway());
        if !setup.addresses.contains(&(ip, prefix)) {
            return Ok(Some(format!("{NETWORKD} has not set {ip}/{prefix}")));
        }
        if !setup.gateways.contains(&gateway) {
            return Ok(Some(format!(
                "{NETWORKD} has not set the gateway {gateway}"
            )));
        }
    }
    let Some(different) = resolved.difference(profile).await? else {
        return Ok(None);
    };
    let interface = link.interface().as_str();
    Ok(Some(explain(interface, profile, &setup, &different)))
}

/// Why the DNS settings differ. If someone has set them with `resolvectl`, that is the reason,
/// and it names the way back. networkd keeps such a setting until it is reverted, and it outranks
/// every file. It is named only if networkd says that it comes from there, and that it is not what
/// the profile has.
fn explain(
    interface: &str,
    profile: &Profile,
    setup: &LinkSetup,
    different: &Difference,
) -> String {
    let servers = different.servers
        && setup
            .runtime_dns_servers
            .as_ref()
            .is_some_and(|runtime| !has_servers_of(runtime, profile));
    let mode = setup.runtime_dns_over_tls.as_deref().filter(|runtime| {
        different.mode.is_some() && *runtime != profile.dns_over_tls.resolved_mode()
    });

    let what = match (servers, mode) {
        (false, None) => return different.first_text(),
        (true, None) => "other DNS servers".to_owned(),
        (false, Some(mode)) => format!("the DoT mode \"{mode}\""),
        (true, Some(mode)) => format!("other DNS servers and the DoT mode \"{mode}\""),
    };
    let mut text = format!(
        "{interface} has {what}, set with resolvectl. \
         To undo that, run: resolvectl revert {interface}"
    );
    // What the setting does not explain stays.
    if different.servers && !servers {
        text = format!("{text}. {}", Difference::servers_text());
    }
    if let (Some(in_use), None) = (&different.mode, mode) {
        text = format!("{text}. {}", Difference::mode_text(in_use));
    }
    text
}

/// Whether `servers` are those of `profile`, in any order.
fn has_servers_of(servers: &[IpAddr], profile: &Profile) -> bool {
    let mut wanted: Vec<IpAddr> = profile
        .dns_servers
        .as_slice()
        .iter()
        .map(|s| (*s).into())
        .collect();
    let mut servers = servers.to_vec();
    for list in [&mut wanted, &mut servers] {
        list.sort_unstable();
        list.dedup();
    }
    servers == wanted
}

async fn is_answered(bus: &Bus, interface: &str, gateway: Ipv4Addr, deadline: Instant) -> bool {
    loop {
        // An error is no answer either. The route may only be about to appear.
        if bus.is_reachable(interface, gateway).await.unwrap_or(false) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use netui_helper::DnsServers;

    use super::*;

    fn profile(servers: &[&str], dns_over_tls: DnsOverTlsMode) -> Profile {
        let servers = servers
            .iter()
            .map(|server| server.parse().expect("a server"));
        Profile {
            address: None,
            dns_servers: DnsServers::new(servers.collect()).expect("servers"),
            dns_over_tls,
        }
    }

    fn runtime(servers: &[&str], mode: Option<&str>) -> LinkSetup {
        let servers: Vec<IpAddr> = servers
            .iter()
            .map(|s| s.parse().expect("a server"))
            .collect();
        LinkSetup {
            runtime_dns_servers: Some(servers).filter(|servers| !servers.is_empty()),
            runtime_dns_over_tls: mode.map(Into::into),
            ..LinkSetup::default()
        }
    }

    const REVERT: &str = "To undo that, run: resolvectl revert wlan3";

    #[test]
    fn a_runtime_setting_that_differs_is_named_with_the_command() {
        let profile = profile(&["9.9.9.9", "149.112.112.112"], DnsOverTlsMode::Strict);
        // IPv6 and several servers, as `resolvectl dns wlan3 ...` sets them.
        let setup = runtime(&["2620:fe::fe", "10.0.0.53"], Some("no"));
        let both = Difference {
            servers: true,
            mode: Some("no".into()),
        };

        let text = explain("wlan3", &profile, &setup, &both);

        assert_eq!(
            text,
            format!(
                "wlan3 has other DNS servers and the DoT mode \"no\", set with resolvectl. \
                 {REVERT}"
            )
        );
    }

    /// What `resolvectl` does not explain is still said, after the way back.
    #[test]
    fn what_a_runtime_setting_does_not_explain_stays() {
        let profile = profile(&["9.9.9.9"], DnsOverTlsMode::Strict);
        let setup = runtime(&["10.0.0.53"], None);
        let both = Difference {
            servers: true,
            mode: Some("opportunistic".into()),
        };

        let text = explain("wlan3", &profile, &setup, &both);

        assert_eq!(
            text,
            format!(
                "wlan3 has other DNS servers, set with resolvectl. {REVERT}. \
                 systemd-resolved uses the mode \"opportunistic\" instead"
            )
        );
    }

    /// Never a guess: without a runtime value that differs, the text is the old one.
    #[test]
    fn without_a_runtime_value_that_differs_the_text_is_the_old_one() {
        let profile = profile(&["9.9.9.9", "149.112.112.112"], DnsOverTlsMode::Strict);
        let servers = Difference {
            servers: true,
            mode: None,
        };
        let mode = Difference {
            servers: false,
            mode: Some("no".into()),
        };
        let cases = [
            // Nothing is said to come from run time.
            (
                LinkSetup::default(),
                &servers,
                "systemd-resolved uses other DNS servers",
            ),
            // The same servers, in another order, so they are not the cause.
            (
                runtime(&["149.112.112.112", "9.9.9.9"], None),
                &servers,
                "systemd-resolved uses other DNS servers",
            ),
            // A runtime mode that does not explain the mode in use.
            (
                runtime(&[], Some("yes")),
                &mode,
                "systemd-resolved uses the mode \"no\" instead",
            ),
            // resolved has the mode of the profile, whatever networkd says.
            (
                runtime(&[], Some("no")),
                &servers,
                "systemd-resolved uses other DNS servers",
            ),
            // A runtime setting of the other field.
            (
                runtime(&["10.0.0.53"], None),
                &mode,
                "systemd-resolved uses the mode \"no\" instead",
            ),
        ];

        for (setup, difference, expected) in cases {
            assert_eq!(explain("wlan3", &profile, &setup, difference), expected);
        }
    }
}
