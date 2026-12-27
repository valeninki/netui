//! The loop that keeps the network list up to date, for both Wi-Fi services.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use crate::app::{BackendEvent, Source};

use super::{BackendError, WifiBackend, send_failure};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const EMPTY_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const SCAN_REQUEST_INTERVAL: Duration = Duration::from_secs(10);
const SCAN_POLL_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const RETRY_DELAY: Duration = Duration::from_secs(2);

/// What a service says at the start of a round.
pub(super) enum WifiState {
    Off,
    On { scanning: bool },
}

/// What the loop needs from a service besides [`WifiBackend`]. Everything in which the services
/// differ is in here.
#[async_trait]
pub(super) trait WatchedWifi: WifiBackend + 'static {
    /// An error ends the round, and the user is told.
    async fn state(&self) -> Result<WifiState, BackendError>;
    async fn is_scan_running(&self) -> Result<bool, BackendError>;
    /// Whether an error only says that Wi-Fi is off.
    fn means_off(error: &BackendError) -> bool;
    /// Returns once the list may be out of date.
    async fn wait_for_change(&self) -> Result<(), BackendError>;
}

/// `actions_ended` is `App`'s count. See [`BackendEvent::WifiNetworksUpdated`].
pub(super) fn spawn<B: WatchedWifi>(
    backend: B,
    sender: mpsc::Sender<BackendEvent>,
    mut actions_ended: watch::Receiver<u64>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_scan = None;

        loop {
            let mut scan_active = match backend.state().await {
                Ok(WifiState::On { scanning }) => scanning,
                Ok(WifiState::Off) => {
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
                    Err(error) if B::means_off(&error) => {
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
                Err(error) if B::means_off(&error) => {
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

            let change = tokio::time::timeout(refresh_interval, backend.wait_for_change());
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

fn scan_in_progress(error: &BackendError) -> bool {
    matches!(error, BackendError::Operation(message) if message.contains("InProgress"))
}

async fn send_wifi_turned_off(sender: &mpsc::Sender<BackendEvent>) -> bool {
    sender.send(BackendEvent::WifiTurnedOff).await.is_ok()
}

/// Reports that the service did not answer. That also ends a scan, because `App` lets no
/// action start during one.
async fn send_no_answer(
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
