//! Keeps the network list up to date, for whichever Wi-Fi service is running.
//!
//! [`spawn`] follows the bus names of the services, and [`listen`] the one that netui uses. No
//! call here can start a service: the bus is only asked who owns a name, and everything else goes
//! to that owner.

use std::{
    collections::BTreeMap,
    future::pending,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{
    FutureExt, StreamExt,
    future::ready,
    stream::{BoxStream, SelectAll, select_all},
};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
};
use zbus::{
    Connection, MatchRule, Message, MessageStream,
    fdo::{DBusProxy, NameOwnerChanged},
    match_rule,
    message::Type,
    names::{BusName, OwnedUniqueName},
};

use crate::app::{BackendEvent, Source};

use super::{
    ActiveWifiBackend, BackendError, WifiBackend, WifiService,
    bus::{BUS, Bus, within},
    call_error, send_failure, wifi_service_owners,
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const EMPTY_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const SCAN_REQUEST_INTERVAL: Duration = Duration::from_secs(10);
const SCAN_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// What a service says at the start of a round.
pub(super) enum WifiState {
    Off,
    On { scanning: bool },
}

/// Yields something each time the list may have become out of date.
pub(super) type Changes = BoxStream<'static, ()>;

/// What [`listen`] needs from a service besides [`WifiBackend`]. Everything in which the services
/// differ is in here.
#[async_trait]
pub(super) trait WatchedWifi: WifiBackend {
    /// An error ends the round, and the user is told.
    async fn state(&self) -> Result<WifiState, BackendError>;
    async fn is_scan_running(&self) -> Result<bool, BackendError>;
    /// Covers everything from the moment that this returns, also adapters that come later.
    async fn changes(&self) -> Result<Changes, BackendError>;
}

/// The start of a rule for [`subscribe`].
pub(super) fn signals_from<'a>(service: &'a BusName<'_>) -> match_rule::Builder<'a> {
    MatchRule::builder().msg_type(Type::Signal).sender(service)
}

/// The signals that match one of `rules` and are `wanted`.
pub(super) async fn subscribe<'a>(
    connection: &Connection,
    rules: impl IntoIterator<Item = zbus::Result<MatchRule<'a>>>,
    wanted: fn(&Message) -> bool,
) -> zbus::Result<Changes> {
    let mut signals = SelectAll::new();
    for rule in rules {
        let rule = rule?.into_owned();
        signals.push(MessageStream::for_match_rule(rule, connection, None).await?);
    }
    let signals = signals.filter_map(move |signal| ready(signal.ok().filter(wanted).map(drop)));
    Ok(signals.boxed())
}

/// Runs until netui quits. `actions_ended` is `App`'s count. See
/// [`BackendEvent::WifiNetworksUpdated`].
pub fn spawn(
    bus: Bus,
    sender: mpsc::Sender<BackendEvent>,
    mut actions_ended: watch::Receiver<u64>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut has_failed = false;
        while let Err(error) = follow_services(&bus, &sender, &mut actions_ended, has_failed).await
        {
            has_failed = true;
            if !send_unusable(&sender, Source::Wifi, error).await {
                return;
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    })
}

type Owners = BTreeMap<WifiService, OwnedUniqueName>;

/// The service to use, and its connection to the bus. A service that was restarted has a new one.
fn in_use(owners: &Owners) -> Option<(WifiService, OwnedUniqueName)> {
    let (service, owner) = owners.first_key_value()?;
    Some((*service, owner.clone()))
}

/// Listens to the service that is running, and to another one when that changes. Fails if the bus
/// does, and otherwise returns only if netui quits.
async fn follow_services(
    bus: &Bus,
    sender: &mpsc::Sender<BackendEvent>,
    actions_ended: &mut watch::Receiver<u64>,
    has_failed: bool,
) -> Result<(), BackendError> {
    let limit = bus.timeouts.call;
    let connection = bus.connect(limit).await?;
    // Before asking for the owners, so that no change can come in between.
    let mut changes = within(BUS, limit, owner_changes(&connection)).await?;
    let mut owners = wifi_service_owners(&connection, limit).await?;
    let mut current = in_use(&owners);

    if has_failed {
        // Whatever is still listed is from before the failure.
        let left = BackendEvent::WifiServiceLeft { stopped: None };
        for event in [left, BackendEvent::Recovered(Source::Wifi)] {
            if sender.send(event).await.is_err() {
                return Ok(());
            }
        }
    }
    if current.is_none() && !send_log(sender, "neither iwd nor wpa_supplicant is running").await {
        return Ok(());
    }

    loop {
        let next = next_service(&mut changes, &mut owners, &current);
        let next = match current.clone() {
            Some((service, owner)) => {
                let connection = connection.clone();
                let backend = ActiveWifiBackend::new(service, owner, connection, bus.timeouts);
                tokio::select! {
                    // First, because a service that goes also fails the calls that wait for it.
                    biased;
                    next = next => next?,
                    () = listen_to(&backend, sender, actions_ended) => return Ok(()),
                }
            }
            None => next.await?,
        };

        if let Some((left, _)) = current {
            let is_replaced = next.as_ref().is_some_and(|(service, _)| *service < left);
            let stopped = (!is_replaced).then(|| left.label());
            let event = BackendEvent::WifiServiceLeft { stopped };
            if sender.send(event).await.is_err() {
                return Ok(());
            }
        }
        if let Some((service, _)) = &next
            && !send_log(sender, &format!("using {}", service.label())).await
        {
            return Ok(());
        }
        current = next;
    }
}

async fn owner_changes(
    connection: &Connection,
) -> Result<BoxStream<'static, (WifiService, NameOwnerChanged)>, BackendError> {
    let failed = |error| call_error(BUS, error);
    let dbus = DBusProxy::new(connection).await.map_err(failed)?;
    let mut changes = Vec::new();
    for service in WifiService::ALL {
        let name = service.bus_name();
        let of_service = dbus
            .receive_name_owner_changed_with_args(&[(0, name.as_str())])
            .await
            .map_err(failed)?;
        changes.push(of_service.map(move |change| (service, change)));
    }
    Ok(select_all(changes).boxed())
}

/// Waits until netui has to use another service than `current`, or none.
async fn next_service(
    changes: &mut BoxStream<'static, (WifiService, NameOwnerChanged)>,
    owners: &mut Owners,
    current: &Option<(WifiService, OwnedUniqueName)>,
) -> Result<Option<(WifiService, OwnedUniqueName)>, BackendError> {
    loop {
        let Some((service, change)) = changes.next().await else {
            return Err(BackendError::Operation(format!(
                "the connection to {BUS} was lost"
            )));
        };
        let change = change.args().map_err(|error| call_error(BUS, error))?;
        match change.new_owner().as_ref() {
            Some(owner) => owners.insert(service, owner.to_owned().into()),
            None => owners.remove(&service),
        };
        let next = in_use(owners);
        if next != *current {
            return Ok(next);
        }
    }
}

async fn listen_to(
    backend: &ActiveWifiBackend,
    sender: &mpsc::Sender<BackendEvent>,
    actions_ended: &mut watch::Receiver<u64>,
) {
    match backend {
        ActiveWifiBackend::Iwd(backend) => listen(backend, sender, actions_ended).await,
        ActiveWifiBackend::WpaSupplicant(backend) => listen(backend, sender, actions_ended).await,
    }
}

/// Keeps the list of one service up to date. Returns only if netui quits.
async fn listen<B: WatchedWifi>(
    backend: &B,
    sender: &mpsc::Sender<BackendEvent>,
    actions_ended: &mut watch::Receiver<u64>,
) {
    let mut changes = loop {
        match backend.changes().await {
            Ok(changes) => break changes,
            Err(error) => {
                if !send_unusable(sender, Source::Wifi, error).await {
                    return;
                }
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    };

    // Holds at most one change, so a hundred of them during a round lead to one more round.
    let changed = Notify::new();
    // Goes on while the list is being read: zbus delivers nothing else on this connection, also no
    // answers, once the queue of a signal is full.
    let note_changes = async {
        while changes.next().await.is_some() {
            changed.notify_one();
        }
        // The connection is lost, which `follow_services` notices as well.
        pending().await
    };
    tokio::select! {
        () = note_changes => {}
        () = refresh(backend, sender, actions_ended, &changed) => {}
    }
}

/// Reads the list again and again. Returns only if netui quits.
async fn refresh<B: WatchedWifi>(
    backend: &B,
    sender: &mpsc::Sender<BackendEvent>,
    actions_ended: &mut watch::Receiver<u64>,
    changed: &Notify,
) {
    let mut last_scan = None;

    loop {
        // What has changed until now is about to be read.
        let _ = changed.notified().now_or_never();

        let mut scan_active = match backend.state().await {
            Ok(WifiState::On { scanning }) => scanning,
            Ok(WifiState::Off) => {
                last_scan = None;
                if sender.send(BackendEvent::WifiTurnedOff).await.is_err() {
                    return;
                }
                let _ = tokio::time::timeout(EMPTY_REFRESH_INTERVAL, changed.notified()).await;
                continue;
            }
            Err(error) => {
                if !send_unusable(sender, Source::Wifi, error).await {
                    return;
                }
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
        };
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
                // The adapter has gone since the start of the round, which now says so.
                Err(BackendError::NoStation) => continue,
                Err(error) if error.is_timeout() => {
                    if !send_unusable(sender, Source::WifiScan, error).await {
                        return;
                    }
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
                Err(error) => {
                    if !send_failure(
                        sender,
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
            Err(error) if error.is_timeout() => {
                if !send_unusable(sender, Source::Wifi, error).await {
                    return;
                }
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
            Err(error) => {
                if !send_failure(sender, Source::Wifi, error.to_string()).await {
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

        tokio::select! {
            _ = tokio::time::timeout(refresh_interval, changed.notified()) => {}
            // The list may have been read before the action took effect.
            _ = actions_ended.changed() => {}
        }
    }
}

fn scan_in_progress(error: &BackendError) -> bool {
    matches!(error, BackendError::Operation(message) if message.contains("InProgress"))
}

async fn send_log(sender: &mpsc::Sender<BackendEvent>, message: &str) -> bool {
    let event = BackendEvent::Log(format!("[Wi-Fi] {message}"));
    sender.send(event).await.is_ok()
}

/// Reports an error that leaves nothing else to do than to try again. That also ends a scan,
/// because `App` lets no action start during one.
async fn send_unusable(
    sender: &mpsc::Sender<BackendEvent>,
    source: Source,
    error: BackendError,
) -> bool {
    send_failure(sender, source, error.to_string()).await
        && sender
            .send(BackendEvent::WifiScanStateChanged(false))
            .await
            .is_ok()
}
