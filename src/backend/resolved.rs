use tokio::fs;
use zbus::proxy;

use super::{
    BackendError, DnsOverTlsMode,
    bus::{BUS, Bus, within},
    dbus_service_error, service_has_owner,
};

const RESOLVED_SERVICE: &str = "org.freedesktop.resolve1";
const RESOLVED_MANAGER_PATH: &str = "/org/freedesktop/resolve1";

#[proxy(
    interface = "org.freedesktop.resolve1.Manager",
    default_service = "org.freedesktop.resolve1",
    default_path = "/org/freedesktop/resolve1"
)]
trait ResolvedManager {
    fn set_link_dns_over_tls(&self, ifindex: i32, mode: &str) -> zbus::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsPolicyUpdate {
    Applied,
    SkippedUnavailable,
}

pub async fn set_link_dns_over_tls(
    bus: &Bus,
    interface: &str,
    mode: DnsOverTlsMode,
) -> Result<DnsPolicyUpdate, BackendError> {
    let connection = bus.connect(bus.timeouts.authorize).await?;
    let has_owner = service_has_owner(&connection, RESOLVED_SERVICE);
    if !within(BUS, bus.timeouts.call, has_owner).await? {
        return Ok(DnsPolicyUpdate::SkippedUnavailable);
    }

    let ifindex = fs::read_to_string(format!("/sys/class/net/{interface}/ifindex"))
        .await
        .map_err(io_error)?
        .trim()
        .parse::<i32>()
        .map_err(|error| {
            BackendError::Operation(format!("invalid ifindex for {interface}: {error}"))
        })?;
    let manager = ResolvedManagerProxy::builder(&connection)
        .destination(RESOLVED_SERVICE)
        .map_err(resolved_error)?
        .path(RESOLVED_MANAGER_PATH)
        .map_err(resolved_error)?
        .build()
        .await
        .map_err(resolved_error)?;

    match manager
        .set_link_dns_over_tls(ifindex, mode.resolved_mode())
        .await
    {
        Ok(()) => Ok(DnsPolicyUpdate::Applied),
        Err(error) => match resolved_error(error) {
            error if error.is_service_unavailable() => Ok(DnsPolicyUpdate::SkippedUnavailable),
            error => Err(error),
        },
    }
}

fn io_error(error: std::io::Error) -> BackendError {
    BackendError::Operation(error.to_string())
}

fn resolved_error(error: zbus::Error) -> BackendError {
    dbus_service_error(RESOLVED_SERVICE, error)
}
