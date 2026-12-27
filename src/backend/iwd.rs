use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use netui_helper::bus_error;
use serde::{Serialize, Serializer};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use zbus::{
    Connection, DBusError, OwnedObjectPath, OwnedVariant, Signature, Type, fdo::PropertiesProxy,
    interface, proxy, proxy::CacheProperties,
};

use crate::{
    app::{BackendEvent, Source},
    secret::Secret,
};

use super::{
    BackendError, NetworkObjects, NetworkRows, Passphrase, WifiBackend, WifiNetwork, WifiSecurity,
    add_network,
    bus::{Cancel, Timeouts, within},
    call_error, no_saved_profile, send_failure, send_no_answer, unless_gone,
};

pub const IWD_SERVICE: &str = "net.connman.iwd";

const IWD_ROOT_PATH: &str = "/net/connman/iwd";
const PASSWORD_AGENT_PATH: &str = "/org/netui/IwdPasswordAgent";
const STATION_INTERFACE: &str = "net.connman.iwd.Station";
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const EMPTY_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const SCAN_REQUEST_INTERVAL: Duration = Duration::from_secs(10);
const SCAN_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// How long to give iwd to end a canceled `Connect` before asking again.
const STOP_RETRY_DELAY: Duration = Duration::from_millis(500);

#[proxy(
    interface = "net.connman.iwd.Station",
    default_service = "net.connman.iwd"
)]
trait IwdStation {
    fn scan(&self) -> zbus::Result<()>;
    fn disconnect(&self) -> zbus::Result<()>;
    fn get_ordered_networks(&self) -> zbus::Result<Vec<(OwnedObjectPath, i16)>>;

    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn scanning(&self) -> zbus::Result<bool>;
}

/// Every station is also a device, at the same path.
#[proxy(
    interface = "net.connman.iwd.Device",
    default_service = "net.connman.iwd"
)]
trait IwdDevice {
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
}

#[proxy(
    interface = "net.connman.iwd.Network",
    default_service = "net.connman.iwd"
)]
trait IwdNetwork {
    fn connect(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;

    #[zbus(property, name = "Type")]
    fn network_type(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;

    /// Reading this fails if the network is not saved.
    #[zbus(property, name = "KnownNetwork")]
    fn known_network(&self) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "net.connman.iwd.KnownNetwork",
    default_service = "net.connman.iwd"
)]
trait IwdKnownNetwork {
    fn forget(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "net.connman.iwd.Daemon",
    default_service = "net.connman.iwd",
    default_path = "/net/connman/iwd"
)]
trait IwdDaemon {
    fn get_info(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
}

#[proxy(
    interface = "net.connman.iwd.AgentManager",
    default_service = "net.connman.iwd"
)]
trait IwdAgentManager {
    fn register_agent(&self, path: OwnedObjectPath) -> zbus::Result<()>;
    fn unregister_agent(&self, path: OwnedObjectPath) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.DBus.Introspectable",
    default_service = "net.connman.iwd"
)]
trait Introspectable {
    fn introspect(&self) -> zbus::Result<String>;
}

#[derive(Debug, DBusError)]
#[zbus(prefix = "net.connman.iwd.Agent.Error")]
enum AgentError {
    Canceled,
}

/// The passphrase as the reply to iwd. The only place where the text leaves its [`Secret`]: zbus
/// copies it into the message, and drops this once the message is sent. It does not overwrite the
/// message.
struct PassphraseReply(Secret);

impl Serialize for PassphraseReply {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.expose())
    }
}

impl Type for PassphraseReply {
    const SIGNATURE: &'static Signature = <str as Type>::SIGNATURE;
}

/// A question of iwd that waits for its answer. Dropping it refuses.
type PassphraseRequest = oneshot::Sender<Secret>;

/// iwd asks it for the passphrase of a network. If another program without an agent connects to
/// a network, iwd can ask this one too, so it refuses for every network but the one that netui is
/// joining. The rest is up to [`IwdBackend::join`].
struct PasswordAgent {
    network: OwnedObjectPath,
    requests: mpsc::Sender<PassphraseRequest>,
}

#[interface(name = "net.connman.iwd.Agent")]
impl PasswordAgent {
    async fn request_passphrase(
        &self,
        network: OwnedObjectPath,
    ) -> Result<PassphraseReply, AgentError> {
        if network != self.network {
            return Err(AgentError::Canceled);
        }
        let (request, answer) = oneshot::channel();
        // Both fail once netui no longer joins the network.
        let sent = self.requests.send(request).await;
        sent.map_err(|_| AgentError::Canceled)?;
        let passphrase = answer.await.map_err(|_| AgentError::Canceled)?;
        Ok(PassphraseReply(passphrase))
    }
}

/// What it takes to join a network.
struct Preparations<'a> {
    station: IwdStationProxy<'a>,
    network: IwdNetworkProxy<'a>,
    /// What iwd asks the agent about this network.
    requests: mpsc::Receiver<PassphraseRequest>,
}

/// The prompt that is open while iwd waits for the passphrase.
struct Prompt {
    events: mpsc::Sender<BackendEvent>,
    request: PassphraseRequest,
    /// Ends without a passphrase if the user closes the prompt.
    typed: mpsc::Receiver<Secret>,
}

impl Prompt {
    async fn open(
        events: mpsc::Sender<BackendEvent>,
        network: &WifiNetwork,
        request: PassphraseRequest,
    ) -> Self {
        let (answer, typed) = mpsc::channel(1);
        let event = BackendEvent::AskPassword {
            network: network.clone(),
            answer,
        };
        // If nobody takes it, the answer is dropped, which is the same as closing the prompt.
        let _ = events.send(event).await;
        Self {
            events,
            request,
            typed,
        }
    }

    /// Never ends if no prompt is open.
    async fn typed(prompt: &mut Option<Self>) -> Option<Secret> {
        match prompt {
            Some(prompt) => prompt.typed.recv().await,
            None => std::future::pending().await,
        }
    }

    /// Refuses, and closes the prompt because of `reason`. If the user has canceled, it is closed
    /// already.
    async fn close(self, reason: &BackendError) {
        let Self {
            events,
            request,
            typed,
        } = self;
        drop((request, typed));
        if !matches!(reason, BackendError::Canceled) {
            let event = BackendEvent::ActionProgress(reason.to_string());
            let _ = events.send(event).await;
        }
    }
}

// Every proxy whose properties are read is built with `CacheProperties::No`. zbus applies the
// connection's method timeout to a plain `Get`, but would fill the cache without any limit.
#[derive(Clone)]
pub struct IwdBackend {
    connection: Connection,
    timeouts: Timeouts,
}

impl IwdBackend {
    /// To connect to a network, the method timeout of `connection` has to be longer than
    /// `timeouts.join` and `timeouts.cancel` together.
    pub(crate) fn from_connection(connection: Connection, timeouts: Timeouts) -> Self {
        Self {
            connection,
            timeouts,
        }
    }

    pub fn spawn_listener(
        &self,
        sender: mpsc::Sender<BackendEvent>,
        mut actions_ended: watch::Receiver<u64>,
    ) -> JoinHandle<()> {
        let backend = self.clone();

        tokio::spawn(async move {
            let mut last_scan = None;

            loop {
                match backend.is_wifi_active().await {
                    Ok(true) => {}
                    Ok(false) => {
                        last_scan = None;
                        if !send_wifi_turned_off(&sender).await {
                            return;
                        }
                        tokio::time::sleep(EMPTY_REFRESH_INTERVAL).await;
                        continue;
                    }
                    Err(error) if wifi_is_off_error(&error) => {
                        last_scan = None;
                        if !send_wifi_turned_off(&sender).await {
                            return;
                        }
                        tokio::time::sleep(EMPTY_REFRESH_INTERVAL).await;
                        continue;
                    }
                    Err(error) if error.is_timeout() => {
                        if !send_no_answer(&sender, Source::Wifi, error).await {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    Err(error) => {
                        if !send_failure(&sender, Source::Wifi, error.to_string()).await {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                }

                let mut scan_active = backend.is_scan_running().await.unwrap_or(false);
                let scan_due = last_scan
                    .map(|instant: Instant| instant.elapsed() >= SCAN_REQUEST_INTERVAL)
                    .unwrap_or(true);

                if !scan_active && scan_due {
                    if sender
                        .send(BackendEvent::WifiScanStateChanged(true))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    last_scan = Some(Instant::now());

                    match backend.scan().await {
                        Ok(()) => scan_active = true,
                        Err(error) if scan_in_progress(&error) => scan_active = true,
                        Err(error) if wifi_is_off_error(&error) => {
                            last_scan = None;
                            if !send_wifi_turned_off(&sender).await {
                                return;
                            }
                            tokio::time::sleep(EMPTY_REFRESH_INTERVAL).await;
                            continue;
                        }
                        Err(error) if error.is_timeout() => {
                            if !send_no_answer(&sender, Source::WifiScan, error).await {
                                return;
                            }
                            tokio::time::sleep(RETRY_DELAY).await;
                            continue;
                        }
                        Err(error) => {
                            if !send_failure(
                                &sender,
                                Source::WifiScan,
                                format!("Wi-Fi scan request failed: {error}"),
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }

                    if scan_active {
                        let recovered = BackendEvent::Recovered(Source::WifiScan);
                        if sender.send(recovered).await.is_err() {
                            return;
                        }
                    }
                }

                let actions_seen = *actions_ended.borrow_and_update();
                let refresh_interval = match backend.get_networks().await {
                    Ok(networks) => {
                        let refresh_interval = if networks.is_empty() {
                            EMPTY_REFRESH_INTERVAL
                        } else {
                            REFRESH_INTERVAL
                        };
                        if sender
                            .send(BackendEvent::WifiNetworksUpdated {
                                networks,
                                actions_seen,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                        refresh_interval
                    }
                    Err(error) if wifi_is_off_error(&error) => {
                        last_scan = None;
                        if !send_wifi_turned_off(&sender).await {
                            return;
                        }
                        EMPTY_REFRESH_INTERVAL
                    }
                    Err(error) if error.is_timeout() => {
                        if !send_no_answer(&sender, Source::Wifi, error).await {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    Err(error) => {
                        if !send_failure(&sender, Source::Wifi, error.to_string()).await {
                            return;
                        }
                        RETRY_DELAY
                    }
                };

                let scan_active = backend.is_scan_running().await.unwrap_or(scan_active);
                if sender
                    .send(BackendEvent::WifiScanStateChanged(scan_active))
                    .await
                    .is_err()
                {
                    return;
                }
                let refresh_interval = if scan_active {
                    SCAN_POLL_INTERVAL
                } else {
                    refresh_interval
                };

                let change =
                    tokio::time::timeout(refresh_interval, backend.wait_for_station_change());
                let change = tokio::select! {
                    change = change => change,
                    // The list may have been read before the action took effect.
                    _ = actions_ended.changed() => continue,
                };
                match change {
                    Ok(Ok(())) | Err(_) => {}
                    Ok(Err(error)) => {
                        if !send_failure(&sender, Source::Wifi, error.to_string()).await {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                    }
                }
            }
        })
    }

    async fn station_paths(&self) -> Result<Vec<String>, BackendError> {
        let root = self.introspect(IWD_ROOT_PATH).await?;
        let mut stations = Vec::new();

        // iwd does not provide ObjectManager, so walk root -> adapter -> device.
        for adapter in child_nodes(&root) {
            let adapter_path = format!("{IWD_ROOT_PATH}/{adapter}");
            let Some(adapter_xml) = unless_gone(self.introspect(&adapter_path).await)? else {
                continue;
            };

            if exposes_interface(&adapter_xml, STATION_INTERFACE) {
                stations.push(adapter_path);
                continue;
            }

            for device in child_nodes(&adapter_xml) {
                let device_path = format!("{adapter_path}/{device}");
                let Some(device_xml) = unless_gone(self.introspect(&device_path).await)? else {
                    continue;
                };

                if exposes_interface(&device_xml, STATION_INTERFACE) {
                    stations.push(device_path);
                }
            }
        }

        Ok(stations)
    }

    async fn introspect(&self, path: &str) -> Result<String, BackendError> {
        IntrospectableProxy::builder(&self.connection)
            .path(path)
            .build()
            .await
            .map_err(dbus_error)?
            .introspect()
            .await
            .map_err(dbus_error)
    }

    async fn station_proxy<'a>(
        &'a self,
        path: &'a str,
    ) -> Result<IwdStationProxy<'a>, BackendError> {
        IwdStationProxy::builder(&self.connection)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn is_scan_running(&self) -> Result<bool, BackendError> {
        for station_path in self.station_paths().await? {
            if self
                .station_proxy(&station_path)
                .await?
                .scanning()
                .await
                .map_err(dbus_error)?
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    async fn is_wifi_active(&self) -> Result<bool, BackendError> {
        let station_paths = self.station_paths().await?;
        if station_paths.is_empty() {
            return Ok(false);
        }

        for path in station_paths {
            let state = self
                .station_proxy(&path)
                .await?
                .state()
                .await
                .map_err(dbus_error)?;
            if !state.eq_ignore_ascii_case("off") {
                return Ok(true);
            }
        }

        Ok(false)
    }

    async fn network_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<IwdNetworkProxy<'_>, BackendError> {
        IwdNetworkProxy::builder(&self.connection)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn agent_manager_proxy(&self) -> Result<IwdAgentManagerProxy<'_>, BackendError> {
        IwdAgentManagerProxy::builder(&self.connection)
            .path(IWD_ROOT_PATH)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn known_network_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<IwdKnownNetworkProxy<'_>, BackendError> {
        IwdKnownNetworkProxy::builder(&self.connection)
            .path(path)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn connect_network(
        &self,
        target: &WifiNetwork,
        passphrase: Passphrase,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        let prepare = within("iwd", self.timeouts.call, self.prepare_to_join(target));
        let result = match cancel.before(prepare).await {
            Ok(preparations) => {
                let result = self.join(target, preparations, passphrase, cancel).await;
                if !matches!(result, Err(BackendError::StopUnconfirmed { .. })) {
                    // Not worth failing for: iwd also forgets the agent of a connection
                    // that closes, and this one closes next.
                    let _ = within("iwd", self.timeouts.call, self.unregister_agent()).await;
                }
                result
            }
            Err(error) => Err(error),
        };

        let _ = self
            .connection
            .object_server()
            .remove::<PasswordAgent, _>(PASSWORD_AGENT_PATH)
            .await;
        result
    }

    /// Everything that comes before `Connect`. None of it changes a connection.
    async fn prepare_to_join<'a>(
        &'a self,
        target: &'a WifiNetwork,
    ) -> Result<Preparations<'a>, BackendError> {
        let station = self.station_proxy(&target.objects.adapter).await?;
        let listed = station.get_ordered_networks().await.map_err(dbus_error)?;
        if !listed
            .iter()
            .any(|(path, _)| *path == target.objects.network)
        {
            return Err(BackendError::Unavailable(format!(
                "Wi-Fi network {:?} is no longer available",
                target.ssid
            )));
        }

        if target.security == WifiSecurity::WpaEnterprise {
            return Err(BackendError::Unavailable(
                "enterprise Wi-Fi authentication is not implemented".into(),
            ));
        }

        let network = self.network_proxy(target.objects.network.clone()).await?;
        let (sender, requests) = mpsc::channel(1);
        let agent = PasswordAgent {
            network: target.objects.network.clone(),
            requests: sender,
        };
        self.connection
            .object_server()
            .at(PASSWORD_AGENT_PATH, agent)
            .await
            .map_err(dbus_error)?;
        self.agent_manager_proxy()
            .await?
            .register_agent(agent_path()?)
            .await
            .map_err(dbus_error)?;

        Ok(Preparations {
            station,
            network,
            requests,
        })
    }

    async fn unregister_agent(&self) -> Result<(), BackendError> {
        self.agent_manager_proxy()
            .await?
            .unregister_agent(agent_path()?)
            .await
            .map_err(dbus_error)
    }

    /// Answers iwd's first question for the passphrase, and refuses every other one. The user
    /// types while iwd waits, because iwd would not ask again: it forgets that the saved
    /// passphrase has failed as soon as it asks (`network_connect_psk` in iwd's `network.c`).
    async fn join(
        &self,
        target: &WifiNetwork,
        preparations: Preparations<'_>,
        passphrase: Passphrase,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        let Preparations {
            station,
            network,
            mut requests,
        } = preparations;
        // From here on, stopping disconnects the station, so do not even start.
        if cancel.is_requested() {
            return Err(BackendError::Canceled);
        }

        let limit = self.timeouts.join;
        let mut attempt = std::pin::pin!(network.connect());
        let mut time_over = std::pin::pin!(tokio::time::sleep(limit));
        let mut passphrase = Some(passphrase);
        let mut prompt = None;
        let reason = loop {
            tokio::select! {
                biased;
                result = &mut attempt => return match (result, prompt) {
                    // Most likely the network has gone out of range.
                    (Err(error), Some(prompt)) => {
                        let error = BackendError::Operation(format!(
                            "iwd stopped waiting for the password of {}: {}",
                            target.ssid,
                            bus_error::text(&error)
                        ));
                        prompt.close(&error).await;
                        Err(error)
                    }
                    (result, _) => result.map_err(dbus_error),
                },
                () = cancel.requested() => break BackendError::Canceled,
                () = &mut time_over => break BackendError::Timeout(match prompt {
                    Some(_) => format!(
                        "the password for {} was not entered within {} seconds",
                        target.ssid,
                        limit.as_secs()
                    ),
                    None => format!(
                        "no connection to {} after {} seconds",
                        target.ssid,
                        limit.as_secs()
                    ),
                }),
                Some(request) = requests.recv() => match passphrase.take() {
                    Some(Passphrase::Typed(typed)) => {
                        let _ = request.send(typed);
                    }
                    Some(Passphrase::Ask(events)) => {
                        prompt = Some(Prompt::open(events, target, request).await);
                    }
                    None => drop(request),
                },
                typed = Prompt::typed(&mut prompt) => {
                    let Some(typed) = typed else {
                        break BackendError::Canceled;
                    };
                    if let Some(prompt) = prompt.take() {
                        let _ = prompt.request.send(typed);
                    }
                }
            }
        };

        // From here on, the agent refuses, also what iwd asks later.
        drop(requests);
        let is_stopped = match prompt {
            Some(prompt) => {
                prompt.close(&reason).await;
                self.refused(&station, attempt).await
            }
            None => self.stop_joining(&station, attempt).await,
        };
        if is_stopped {
            Err(reason)
        } else {
            Err(BackendError::StopUnconfirmed { service: "iwd" })
        }
    }

    /// Waits for iwd to end a `Connect` that got no passphrase. Returns whether it did.
    ///
    /// Without `Disconnect`, because iwd has not left the previous network yet, and that call
    /// would end the connection to it.
    async fn refused(
        &self,
        station: &IwdStationProxy<'_>,
        attempt: Pin<&mut (impl Future<Output = zbus::Result<()>> + Send)>,
    ) -> bool {
        match tokio::time::timeout(self.timeouts.cancel, attempt).await {
            Ok(Err(_)) => true,
            // It has connected all the same.
            Ok(Ok(())) => station.disconnect().await.is_ok(),
            Err(_) => false,
        }
    }

    /// Ends a `Connect` that has not returned yet. Returns whether iwd confirmed it.
    ///
    /// `attempt` has to end as well, because `Disconnect` can come too early: while iwd is
    /// still leaving the previous network it refuses, and while iwd waits for the
    /// passphrase there is nothing to disconnect. Either way it would go on to connect.
    async fn stop_joining(
        &self,
        station: &IwdStationProxy<'_>,
        mut attempt: Pin<&mut (impl Future<Output = zbus::Result<()>> + Send)>,
    ) -> bool {
        let mut disconnected = false;
        let stop = async {
            loop {
                disconnected = station.disconnect().await.is_ok();
                tokio::select! {
                    result = &mut attempt => {
                        // Success means that it got through before the first `Disconnect`,
                        // or in spite of it.
                        return result.is_err() || station.disconnect().await.is_ok();
                    }
                    () = tokio::time::sleep(STOP_RETRY_DELAY) => disconnected = false,
                }
            }
        };

        // iwd never ends a `Connect` that it interrupts while it configures the address.
        // `Disconnect` still works then, so its answer has to do.
        let ended = tokio::time::timeout(self.timeouts.cancel, stop).await;
        ended.unwrap_or(disconnected)
    }

    /// The kernel's name for an adapter.
    async fn device_name(&self, adapter: &OwnedObjectPath) -> Result<String, BackendError> {
        IwdDeviceProxy::builder(&self.connection)
            .path(adapter.clone())
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)?
            .name()
            .await
            .map_err(dbus_error)
    }

    /// Fails if iwd sets addresses, routes and DNS servers itself, or does not say whether it
    /// does. Together with a profile, the link would have both. netui never changes that setting.
    pub async fn require_no_own_addresses(&self) -> Result<(), BackendError> {
        let daemon = IwdDaemonProxy::new(&self.connection)
            .await
            .map_err(dbus_error)?;
        let info = daemon.get_info().await.map_err(dbus_error)?;
        match info.get("NetworkConfigurationEnabled").map(bool::try_from) {
            Some(Ok(false)) => Ok(()),
            Some(Ok(true)) => Err(BackendError::Unavailable(
                "iwd sets addresses and DNS servers itself (EnableNetworkConfiguration=true in \
                 its main.conf), so the profile can only change DoT"
                    .into(),
            )),
            _ => Err(BackendError::Unavailable(
                "iwd does not say whether it sets addresses itself".into(),
            )),
        }
    }

    async fn wait_for_station_change(&self) -> Result<(), BackendError> {
        let mut changes = FuturesUnordered::new();

        for path in self.station_paths().await? {
            let properties = PropertiesProxy::builder(&self.connection)
                .destination(IWD_SERVICE)
                .path(path)
                .build()
                .await
                .map_err(dbus_error)?;
            let mut changed = properties
                .receive_properties_changed()
                .await
                .map_err(dbus_error)?;

            changes.push(async move { changed.next().await });
        }

        if changes.is_empty() {
            tokio::time::sleep(RETRY_DELAY).await;
        } else {
            let _ = changes.next().await;
        }

        Ok(())
    }
}

#[async_trait]
impl WifiBackend for IwdBackend {
    async fn scan(&self) -> Result<(), BackendError> {
        let station_paths = self.station_paths().await?;
        if station_paths.is_empty() {
            return Err(BackendError::Unavailable(
                "iwd is not managing a station interface".into(),
            ));
        }

        let mut active_station = false;
        for path in station_paths {
            let station = self.station_proxy(&path).await?;
            if station
                .state()
                .await
                .map_err(dbus_error)?
                .eq_ignore_ascii_case("off")
            {
                continue;
            }
            active_station = true;
            station.scan().await.map_err(dbus_error)?;
        }

        if !active_station {
            return Err(BackendError::Unavailable(
                "iwd is not managing an active station interface".into(),
            ));
        }

        Ok(())
    }

    async fn get_networks(&self) -> Result<Vec<WifiNetwork>, BackendError> {
        let mut rows = NetworkRows::new();

        for station_path in self.station_paths().await? {
            let adapter = OwnedObjectPath::try_from(station_path).map_err(dbus_error)?;
            let Some(interface) = unless_gone(self.device_name(&adapter).await)? else {
                continue;
            };
            let station = self.station_proxy(&adapter).await?;
            let ordered_networks = station.get_ordered_networks().await.map_err(dbus_error);
            let Some(ordered_networks) = unless_gone(ordered_networks)? else {
                continue;
            };
            for (path, signal) in ordered_networks {
                let network = self.network_proxy(path.clone()).await?;
                let read = async {
                    let ssid = network.name().await?;
                    let network_type = network.network_type().await?;
                    Ok((ssid, network_type, network.connected().await?))
                };
                let read = read.await.map_err(|error: zbus::Error| dbus_error(error));
                let Some((ssid, network_type, connected)) = unless_gone(read)? else {
                    continue;
                };
                let profile = unless_gone(network.known_network().await.map_err(dbus_error))?;
                let security = iwd_security(&network_type);

                add_network(
                    &mut rows,
                    WifiNetwork {
                        ssid_bytes: ssid.clone().into_bytes(),
                        ssid,
                        signal_strength: iwd_signal_to_percentage(signal),
                        security,
                        connected,
                        objects: NetworkObjects {
                            adapter: adapter.clone(),
                            interface: interface.clone(),
                            network: path,
                            profile,
                        },
                    },
                );
            }
        }

        Ok(rows.into_values().collect())
    }

    async fn initiate_connection(
        &self,
        network: &WifiNetwork,
        passphrase: Passphrase,
        cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        self.connect_network(network, passphrase, cancel).await
    }

    async fn disconnect_network(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        // The station may have moved to another network since the row was read.
        let connected = self
            .network_proxy(network.objects.network.clone())
            .await?
            .connected()
            .await
            .map_err(dbus_error)?;
        if !connected {
            return Err(BackendError::Unavailable(format!(
                "Wi-Fi network {:?} is not connected",
                network.ssid
            )));
        }

        self.station_proxy(&network.objects.adapter)
            .await?
            .disconnect()
            .await
            .map_err(dbus_error)
    }

    async fn forget_network(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        let Some(profile) = &network.objects.profile else {
            return Err(no_saved_profile(network));
        };

        self.known_network_proxy(profile.clone())
            .await?
            .forget()
            .await
            .map_err(dbus_error)
    }
}

fn agent_path() -> Result<OwnedObjectPath, BackendError> {
    OwnedObjectPath::try_from(PASSWORD_AGENT_PATH).map_err(dbus_error)
}

fn child_nodes(xml: &str) -> Vec<&str> {
    const PREFIX: &str = "<node name=\"";

    xml.match_indices(PREFIX)
        .filter_map(|(offset, _)| {
            let remainder = &xml[offset + PREFIX.len()..];
            remainder.find('"').map(|end| &remainder[..end])
        })
        .collect()
}

fn exposes_interface(xml: &str, interface: &str) -> bool {
    xml.contains(&format!("<interface name=\"{interface}\""))
}

fn iwd_signal_to_percentage(signal: i16) -> u8 {
    let percentage = (i32::from(signal) + 10_000) * 100 / 6_000;
    percentage.clamp(0, 100) as u8
}

fn iwd_security(network_type: &str) -> WifiSecurity {
    match network_type {
        "open" => WifiSecurity::Open,
        "wep" => WifiSecurity::Wep,
        "psk" => WifiSecurity::WpaPersonal,
        "8021x" => WifiSecurity::WpaEnterprise,
        _ => WifiSecurity::Unknown,
    }
}

fn dbus_error(error: impl Into<zbus::Error>) -> BackendError {
    call_error("iwd", error)
}

fn scan_in_progress(error: &BackendError) -> bool {
    matches!(error, BackendError::Operation(message) if message.contains("InProgress"))
}

async fn send_wifi_turned_off(sender: &mpsc::Sender<BackendEvent>) -> bool {
    sender.send(BackendEvent::WifiTurnedOff).await.is_ok()
}

fn wifi_is_off_error(error: &BackendError) -> bool {
    if error.is_service_unavailable() {
        return true;
    }

    let message = error.to_string().to_ascii_lowercase();
    [
        "iwd is not managing",
        "not managing a station",
        "no station interface",
        "no such device",
        "device not found",
        "powered off",
        "serviceunknown",
        "namehasnoowner",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::wifi_is_off_error;
    use crate::backend::BackendError;

    #[test]
    fn recognizes_non_fatal_iwd_off_states() {
        assert!(wifi_is_off_error(&BackendError::Unavailable(
            "iwd is not managing a station interface".into()
        )));
        assert!(wifi_is_off_error(&BackendError::Operation(
            "device not found".into()
        )));
        assert!(wifi_is_off_error(&BackendError::ServiceUnavailable {
            service: "net.connman.iwd".into(),
        }));
        assert!(!wifi_is_off_error(&BackendError::Operation(
            "permission denied".into()
        )));
    }
}
