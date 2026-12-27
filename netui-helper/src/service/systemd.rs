//! The calls to systemd-networkd and systemd-resolved.
//!
//! None of them starts a service that is not running. networkd reads the files by itself when
//! it starts.

use std::{path::PathBuf, time::Duration};

use serde_json::Value;
use zbus::{Connection, proxy, proxy::CacheProperties, zvariant::OwnedObjectPath};

use super::Error;
use crate::InterfaceName;

const NETWORKD: &str = "systemd-networkd";
const RESOLVED: &str = "systemd-resolved";
const ALREADY_RELOADING: &str = "org.freedesktop.network1.AlreadyReloading";
const NO_SUCH_LINK: &str = "org.freedesktop.resolve1.NoSuchLink";
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[proxy(
    interface = "org.freedesktop.network1.Manager",
    default_service = "org.freedesktop.network1",
    default_path = "/org/freedesktop/network1"
)]
trait NetworkdManager {
    /// Also finds alternative names.
    #[zbus(no_autostart)]
    fn get_link_by_name(&self, name: &str) -> zbus::Result<(i32, OwnedObjectPath)>;
    /// Answers in JSON.
    #[zbus(no_autostart)]
    fn describe_link(&self, ifindex: i32) -> zbus::Result<String>;
    /// Answers when every link uses the file that now matches it.
    #[zbus(no_autostart)]
    fn reload(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.resolve1.Manager",
    default_service = "org.freedesktop.resolve1",
    default_path = "/org/freedesktop/resolve1"
)]
trait ResolvedManager {
    #[zbus(no_autostart)]
    fn get_link(&self, ifindex: i32) -> zbus::Result<OwnedObjectPath>;
    #[zbus(no_autostart)]
    fn reset_server_features(&self) -> zbus::Result<()>;
    /// The mode for links that have none of their own.
    #[zbus(property, name = "DNSOverTLS")]
    fn dns_over_tls(&self) -> zbus::Result<String>;
}

#[proxy(
    interface = "org.freedesktop.resolve1.Link",
    default_service = "org.freedesktop.resolve1"
)]
trait ResolvedLink {
    #[zbus(property, name = "DNSOverTLS")]
    fn dns_over_tls(&self) -> zbus::Result<String>;
}

/// What networkd says about a link.
pub struct Description {
    /// `ether`, `wlan` and so on.
    pub link_type: String,
    /// The `.network` file that the link uses. `None` if networkd does not manage it.
    pub file: Option<PathBuf>,
    index: i32,
    has_carrier: bool,
    /// `None` if the global mode applies.
    dns_over_tls: Option<String>,
}

pub struct Systemd {
    networkd: NetworkdManagerProxy<'static>,
    resolved: ResolvedManagerProxy<'static>,
    /// For an answer.
    patience: Duration,
}

impl Systemd {
    pub async fn new(bus: &Connection, patience: Duration) -> zbus::Result<Self> {
        Ok(Self {
            networkd: NetworkdManagerProxy::new(bus).await?,
            resolved: ResolvedManagerProxy::builder(bus)
                .cache_properties(CacheProperties::No)
                .build()
                .await?,
            patience,
        })
    }

    pub async fn describe(&self, interface: &InterfaceName) -> Result<Description, Error> {
        let description = within(NETWORKD, self.patience, async {
            let (index, _) = self.networkd.get_link_by_name(interface.as_str()).await?;
            let description = self.networkd.describe_link(index).await?;
            serde_json::from_str::<Value>(&description)
                .map(|description| (index, description))
                .map_err(|error| zbus::Error::Failure(error.to_string()))
        });
        let (index, description) = description.await?;

        let text = |key: &str| description.get(key).and_then(Value::as_str);
        let name = text("Name").unwrap_or_default();
        if name != interface.as_str() {
            return Err(Error::OtherName {
                given: interface.as_str().into(),
                name: name.into(),
            });
        }
        let dns_settings = description.get("DNSSettings").and_then(Value::as_array);
        Ok(Description {
            link_type: text("Type").unwrap_or_default().into(),
            file: text("NetworkFile").map(Into::into),
            index,
            has_carrier: text("CarrierState") == Some("carrier"),
            dns_over_tls: dns_settings
                .into_iter()
                .flatten()
                .find_map(|setting| setting.get("DNSOverTLS")?.as_str())
                .map(Into::into),
        })
    }

    /// Makes networkd load all `.network` files, and use them.
    pub async fn reload(&self) -> Result<(), Error> {
        let reload = async {
            loop {
                match self.networkd.reload().await {
                    // It may have read the files before they were changed.
                    Err(zbus::Error::MethodError(name, ..))
                        if name.as_str() == ALREADY_RELOADING => {}
                    result => return result,
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        };
        match within(NETWORKD, self.patience, reload).await {
            Err(Error::NotRunning(_)) => Ok(()),
            result => result,
        }
    }

    /// Waits until resolved has the DoT mode of a connected link from networkd, and makes it
    /// try TLS again with every DNS server.
    ///
    /// Otherwise resolved goes on using plain DNS with the servers it knows, for minutes or
    /// hours, although it reports the new mode.
    pub async fn renew_dns(&self, interface: &InterfaceName) -> Result<(), Error> {
        let link = self.describe(interface).await?;
        if !link.has_carrier {
            // It has no servers yet, and resolved starts afresh with new ones.
            return Ok(());
        }

        let renew = async {
            let path = self.resolved.get_link(link.index).await?;
            let resolved_link = ResolvedLinkProxy::builder(self.resolved.inner().connection())
                .path(path)?
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            let mode = match link.dns_over_tls {
                Some(mode) => mode,
                None => self.resolved.dns_over_tls().await?,
            };
            while resolved_link.dns_over_tls().await? != mode {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            self.resolved.reset_server_features().await
        };
        match within(RESOLVED, self.patience, renew).await {
            Err(Error::NotRunning(_)) => Ok(()),
            result => result,
        }
    }
}

/// Whether networkd or resolved does not know the link. networkd uses the same name for this.
pub fn is_link_gone(error: &Error) -> bool {
    let Error::Service { source, .. } = error else {
        return false;
    };
    matches!(&**source, zbus::Error::MethodError(name, ..) if name.as_str() == NO_SUCH_LINK)
}

/// Runs `work`, and drops it if `service` takes longer than `limit`. zbus itself would wait
/// forever.
pub async fn within<T>(
    service: &'static str,
    limit: Duration,
    work: impl Future<Output = zbus::Result<T>>,
) -> Result<T, Error> {
    let source = match tokio::time::timeout(limit, work).await {
        Ok(Ok(answer)) => return Ok(answer),
        Ok(Err(error)) => error,
        Err(_) => return Err(Error::NoAnswer(service)),
    };
    let is_absent = matches!(
        &source,
        zbus::Error::MethodError(name, ..) if matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        )
    );
    Err(if is_absent {
        Error::NotRunning(service)
    } else {
        Error::Service {
            service,
            source: source.into(),
        }
    })
}
