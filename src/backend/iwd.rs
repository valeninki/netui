use std::{collections::HashMap, future::Future, pin::Pin, time::Duration};

use async_trait::async_trait;
use netui_helper::bus_error;
use serde::{Serialize, Serializer};
use tokio::sync::{mpsc, oneshot};
use zbus::{
    Connection, DBusError, Message, ObjectPath, OwnedObjectPath, OwnedVariant, Signature, Type,
    Variant, interface,
    names::{BusName, OwnedUniqueName},
    proxy,
    proxy::CacheProperties,
};

use super::{
    BackendError, NetworkRows, Passphrase, WifiBackend, add_network,
    bus::{Cancel, Timeouts, within},
    call_error, no_saved_profile,
    signals::{Changes, signals_from, subscribe},
    unless_gone,
    wifi_listener::WifiState,
};
use crate::{
    event::BackendEvent,
    model::{NetworkObjects, WifiNetwork, WifiSecurity, WifiService},
    secret::Secret,
};

const IWD_ROOT_PATH: &str = "/net/connman/iwd";
const PASSWORD_AGENT_PATH: &str = "/org/netui/IwdPasswordAgent";
const IN_PROGRESS: &str = "net.connman.iwd.InProgress";
const STATION_INTERFACE: &str = "net.connman.iwd.Station";
const DEVICE_INTERFACE: &str = "net.connman.iwd.Device";
const KNOWN_NETWORK_INTERFACE: &str = "net.connman.iwd.KnownNetwork";
const INTERFACES_ADDED: &str = "InterfacesAdded";
const INTERFACES_REMOVED: &str = "InterfacesRemoved";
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

    /// Reading this fails if there is none.
    #[zbus(property)]
    fn connected_network(&self) -> zbus::Result<OwnedObjectPath>;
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

    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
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

// Every proxy is built for `service`, never for iwd's own name: a call to that name would start an
// iwd that the user has stopped.
//
// Every proxy whose properties are read is built with `CacheProperties::No`. zbus applies the
// connection's method timeout to a plain `Get`, but would fill the cache without any limit.
pub struct IwdBackend {
    connection: Connection,
    /// The connection of the iwd that was running. Once that one has gone, every call fails.
    service: BusName<'static>,
    timeouts: Timeouts,
}

impl IwdBackend {
    /// To connect to a network, the method timeout of `connection` has to be longer than
    /// `timeouts.join` and `timeouts.cancel` together.
    pub(crate) fn new(connection: Connection, owner: OwnedUniqueName, timeouts: Timeouts) -> Self {
        Self {
            connection,
            service: owner.into(),
            timeouts,
        }
    }

    async fn station_paths(&self) -> Result<Vec<String>, BackendError> {
        let root = self.introspect(IWD_ROOT_PATH).await?;
        let mut stations = Vec::new();

        // Walk root -> adapter -> device.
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
            .destination(&self.service)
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
            .destination(&self.service)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn network_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<IwdNetworkProxy<'_>, BackendError> {
        IwdNetworkProxy::builder(&self.connection)
            .destination(&self.service)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn agent_manager_proxy(&self) -> Result<IwdAgentManagerProxy<'_>, BackendError> {
        IwdAgentManagerProxy::builder(&self.connection)
            .destination(&self.service)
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
            .destination(&self.service)
            .path(path)
            .cache_properties(CacheProperties::No)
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
            .destination(&self.service)
            .path(adapter.clone())
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)?
            .name()
            .await
            .map_err(dbus_error)
    }

    /// Whether the adapter of `network` is connected to it right now, and not to another one. An
    /// adapter with another name by now is not the same.
    pub async fn is_connected(&self, network: &WifiNetwork) -> Result<bool, BackendError> {
        let objects = &network.objects;
        let name = unless_gone(self.device_name(&objects.adapter).await)?;
        if name.as_ref() != Some(&objects.interface) {
            return Ok(false);
        }
        let network = self.network_proxy(objects.network.clone()).await?;
        let connected = network.connected().await.map_err(dbus_error);
        Ok(unless_gone(connected)?.unwrap_or(false))
    }

    /// Fails if iwd sets addresses, routes and DNS servers itself, or does not say whether it
    /// does. Together with a profile, the link would have both. netui never changes that setting.
    pub async fn require_no_own_addresses(&self) -> Result<(), BackendError> {
        let daemon = IwdDaemonProxy::builder(&self.connection)
            .destination(&self.service)
            .build()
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
}

#[async_trait]
impl WifiBackend for IwdBackend {
    async fn scan(&self) -> Result<(), BackendError> {
        let station_paths = self.station_paths().await?;
        if station_paths.is_empty() {
            return Err(BackendError::NoStation);
        }

        for path in station_paths {
            let station = self.station_proxy(&path).await?;
            match station.scan().await.map_err(dbus_error) {
                // It scans already, or is connecting. The other adapters are not asked.
                Err(BackendError::Reply { name, .. }) if name == IN_PROGRESS => return Ok(()),
                result => result?,
            }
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
                            service: WifiService::Iwd,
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

    /// Whether iwd has saved another network with the name of `network`, in range or not. Fails if
    /// one of them cannot be read. `network` itself does not count: iwd still lists it for a
    /// moment after forgetting it.
    async fn has_saved_namesake(&self, network: &WifiNetwork) -> Result<bool, BackendError> {
        let root = self.introspect(IWD_ROOT_PATH).await?;
        for child in child_nodes(&root) {
            let path = format!("{IWD_ROOT_PATH}/{child}");
            let forgotten = network.objects.profile.as_ref();
            if forgotten.is_some_and(|forgotten| forgotten.as_str() == path) {
                continue;
            }
            let xml = self.introspect(&path).await?;
            if !exposes_interface(&xml, KNOWN_NETWORK_INTERFACE) {
                continue;
            }
            let path = OwnedObjectPath::try_from(path).map_err(dbus_error)?;
            let known = self.known_network_proxy(path).await?;
            if known.name().await.map_err(dbus_error)?.as_bytes() == network.ssid_bytes {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The adapter that has the name `interface`. `None` if iwd does not list it, for example
    /// because it is switched off.
    async fn adapter(&self, interface: &str) -> Result<Option<OwnedObjectPath>, BackendError> {
        for path in self.station_paths().await? {
            let adapter = OwnedObjectPath::try_from(path).map_err(dbus_error)?;
            let name = unless_gone(self.device_name(&adapter).await)?;
            if name.as_deref() == Some(interface) {
                return Ok(Some(adapter));
            }
        }
        Ok(None)
    }

    async fn require_profile_support(&self, sets_ip: bool) -> Result<(), BackendError> {
        if sets_ip {
            return self.require_no_own_addresses().await;
        }
        Ok(())
    }

    async fn require_connection(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        if self.is_connected(network).await? {
            return Ok(());
        }
        Err(BackendError::ConnectionLost {
            interface: network.objects.interface.clone(),
            ssid: network.ssid.clone(),
        })
    }

    /// The name of the network that the adapter `interface` is connected to. `None` if there is
    /// none, but also if iwd does not list the adapter or refuses to say.
    async fn connected_ssid(&self, interface: &str) -> Result<Option<Vec<u8>>, BackendError> {
        let Some(adapter) = self.adapter(interface).await? else {
            return Ok(None);
        };
        let station = self.station_proxy(&adapter).await?;
        let network = station.connected_network().await.map_err(dbus_error);
        let Some(network) = unless_gone(network)? else {
            return Ok(None);
        };
        let ssid = self.network_proxy(network).await?.name().await;
        Ok(unless_gone(ssid.map_err(dbus_error))?.map(String::into_bytes))
    }

    async fn state(&self) -> Result<WifiState, BackendError> {
        if self.station_paths().await?.is_empty() {
            return Ok(WifiState::Off);
        }
        Ok(WifiState::On {
            // iwd has just answered, so not knowing this is no reason to stop.
            scanning: self.is_scan_running().await.unwrap_or(false),
        })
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

    async fn changes(&self) -> Result<Changes, BackendError> {
        let mut rules = Vec::new();
        // Of every adapter, also one that comes later.
        for interface in [STATION_INTERFACE, DEVICE_INTERFACE] {
            rules.push(
                signals_from(&self.service)
                    .path_namespace(IWD_ROOT_PATH)
                    .interface("org.freedesktop.DBus.Properties")
                    .member("PropertiesChanged")
                    .add_arg(interface)
                    .build(),
            );
        }
        for member in [INTERFACES_ADDED, INTERFACES_REMOVED] {
            rules.push(
                signals_from(&self.service)
                    .path("/")
                    .interface("org.freedesktop.DBus.ObjectManager")
                    .member(member)
                    .build(),
            );
        }
        subscribe(&self.connection, rules, may_change_the_list)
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

/// Whether a signal is about an adapter. iwd also announces every network and access point that a
/// scan finds, one by one. The end of the scan covers those.
fn may_change_the_list(signal: &Message) -> bool {
    let body = signal.body();
    match signal.header().member().map(|member| member.as_str()) {
        Some(INTERFACES_ADDED) => body
            .deserialize::<(ObjectPath<'_>, HashMap<&str, HashMap<&str, Variant<'_>>>)>()
            .is_ok_and(|(_, interfaces)| interfaces.contains_key(STATION_INTERFACE)),
        Some(INTERFACES_REMOVED) => body
            .deserialize::<(ObjectPath<'_>, Vec<&str>)>()
            .is_ok_and(|(_, interfaces)| interfaces.contains(&STATION_INTERFACE)),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::child_nodes;
    use crate::strategies::{config, edited, text};

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn every_child_is_found(names in prop::collection::vec("[A-Za-z0-9_]{0,8}", 0..=6)) {
            let children: String =
                names.iter().map(|name| format!("  <node name=\"{name}\"/>\n")).collect();
            let xml = format!(
                "<node>\n<interface name=\"net.connman.iwd.Station\">\n\
                 <property name=\"State\" type=\"s\"/>\n</interface>\n{children}</node>\n"
            );
            prop_assert_eq!(child_nodes(&xml), names);
        }

        #[test]
        fn any_xml_can_be_read(
            xml in prop_oneof![
                text(40),
                edited("<node><node name=\"a\"/><node name=\"\u{e9}\"/></node>".into()),
            ],
        ) {
            for child in child_nodes(&xml) {
                prop_assert!(xml.contains(child) && !child.contains('"'));
            }
        }
    }
}
