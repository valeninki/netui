use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use zbus::{
    Connection, proxy,
    proxy::CacheProperties,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

use crate::app::{BackendEvent, Source};

use super::{
    BackendError, NetworkObjects, NetworkRows, WifiBackend, WifiNetwork, WifiSecurity, add_network,
    bus::Cancel, call_error, generic_error, no_saved_profile, send_failure, send_no_answer,
    unless_gone,
};

pub const WPA_SUPPLICANT_SERVICE: &str = "fi.w1.wpa_supplicant1";

const WPA_SUPPLICANT_PATH: &str = "/fi/w1/wpa_supplicant1";
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const EMPTY_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const SCAN_REQUEST_INTERVAL: Duration = Duration::from_secs(10);
const SCAN_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);

#[proxy(
    interface = "fi.w1.wpa_supplicant1",
    default_service = "fi.w1.wpa_supplicant1",
    default_path = "/fi/w1/wpa_supplicant1"
)]
trait WpaSupplicant {
    #[zbus(property)]
    fn interfaces(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    #[zbus(signal)]
    fn interface_added(
        &self,
        interface: OwnedObjectPath,
        properties: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    fn interface_removed(&self, interface: OwnedObjectPath) -> zbus::Result<()>;
}

#[proxy(
    interface = "fi.w1.wpa_supplicant1.Interface",
    default_service = "fi.w1.wpa_supplicant1"
)]
trait WpaInterface {
    fn scan(&self, args: HashMap<&str, Value<'_>>) -> zbus::Result<()>;

    #[zbus(property, name = "BSSs")]
    fn bsses(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    #[zbus(property, name = "CurrentBSS")]
    fn current_bss(&self) -> zbus::Result<OwnedObjectPath>;

    #[zbus(property, name = "Networks")]
    fn networks(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    #[zbus(property)]
    fn scanning(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn ifname(&self) -> zbus::Result<String>;

    fn remove_network(&self, network: OwnedObjectPath) -> zbus::Result<()>;
    fn save_config(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn scan_done(&self, success: bool) -> zbus::Result<()>;

    #[zbus(signal)]
    fn bss_added(
        &self,
        bss: OwnedObjectPath,
        properties: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    fn bss_removed(&self, bss: OwnedObjectPath) -> zbus::Result<()>;
}

#[proxy(
    interface = "fi.w1.wpa_supplicant1.BSS",
    default_service = "fi.w1.wpa_supplicant1"
)]
trait WpaBss {
    #[zbus(property, name = "SSID")]
    fn ssid(&self) -> zbus::Result<Vec<u8>>;

    #[zbus(property)]
    fn signal(&self) -> zbus::Result<i16>;

    #[zbus(property)]
    fn privacy(&self) -> zbus::Result<bool>;

    #[zbus(property, name = "WPA")]
    fn wpa(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

    #[zbus(property, name = "RSN")]
    fn rsn(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
}

#[proxy(
    interface = "fi.w1.wpa_supplicant1.Network",
    default_service = "fi.w1.wpa_supplicant1"
)]
trait WpaNetwork {
    #[zbus(property, name = "Properties")]
    fn properties(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
}

// Every proxy whose properties are read is built with `CacheProperties::No`, as in `iwd.rs`.
#[derive(Clone)]
pub struct WpaSupplicantBackend {
    connection: Connection,
}

impl WpaSupplicantBackend {
    pub(crate) fn from_connection(connection: Connection) -> Self {
        Self { connection }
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
                let mut scan_active = match backend.is_scan_running().await {
                    Err(error) if error.is_timeout() => {
                        if !send_no_answer(&sender, Source::Wifi, error).await {
                            return;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    scanning => scanning.unwrap_or(false),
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

    async fn manager_proxy(&self) -> Result<WpaSupplicantProxy<'_>, BackendError> {
        WpaSupplicantProxy::builder(&self.connection)
            .path(WPA_SUPPLICANT_PATH)
            .map_err(dbus_error)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn interface_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<WpaInterfaceProxy<'_>, BackendError> {
        WpaInterfaceProxy::builder(&self.connection)
            .path(path)
            .map_err(dbus_error)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn bss_proxy(&self, path: OwnedObjectPath) -> Result<WpaBssProxy<'_>, BackendError> {
        WpaBssProxy::builder(&self.connection)
            .path(path)
            .map_err(dbus_error)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn network_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<WpaNetworkProxy<'_>, BackendError> {
        WpaNetworkProxy::builder(&self.connection)
            .path(path)
            .map_err(dbus_error)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn is_scan_running(&self) -> Result<bool, BackendError> {
        let manager = self.manager_proxy().await?;

        for path in manager.interfaces().await.map_err(dbus_error)? {
            if self
                .interface_proxy(path)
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

    /// The saved profiles of one interface.
    async fn profiles(
        &self,
        interface: &WpaInterfaceProxy<'_>,
    ) -> Result<Vec<(OwnedObjectPath, Profile)>, BackendError> {
        let mut profiles = Vec::new();
        for path in interface.networks().await.map_err(dbus_error)? {
            let network = self.network_proxy(path.clone()).await?;
            let properties = network.properties().await.map_err(dbus_error);
            let Some(properties) = unless_gone(properties)? else {
                continue;
            };
            if let Some(profile) = Profile::from_properties(&properties) {
                profiles.push((path, profile));
            }
        }
        Ok(profiles)
    }

    async fn wait_for_change(&self) -> Result<(), BackendError> {
        let manager = self.manager_proxy().await?;
        let mut changes: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send>>> =
            FuturesUnordered::new();
        let mut interface_added = manager
            .receive_interface_added()
            .await
            .map_err(dbus_error)?;
        let mut interface_removed = manager
            .receive_interface_removed()
            .await
            .map_err(dbus_error)?;

        changes.push(Box::pin(async move {
            tokio::select! {
                _ = interface_added.next() => {}
                _ = interface_removed.next() => {}
            }
        }));

        for path in manager.interfaces().await.map_err(dbus_error)? {
            let interface = self.interface_proxy(path).await?;
            let mut scan_done = interface.receive_scan_done().await.map_err(dbus_error)?;
            let mut bss_added = interface.receive_bss_added().await.map_err(dbus_error)?;
            let mut bss_removed = interface.receive_bss_removed().await.map_err(dbus_error)?;

            changes.push(Box::pin(async move {
                tokio::select! {
                    _ = scan_done.next() => {}
                    _ = bss_added.next() => {}
                    _ = bss_removed.next() => {}
                }
            }));
        }

        let _ = changes.next().await;
        Ok(())
    }
}

#[async_trait]
impl WifiBackend for WpaSupplicantBackend {
    async fn scan(&self) -> Result<(), BackendError> {
        let manager = self.manager_proxy().await?;
        let interfaces = manager.interfaces().await.map_err(dbus_error)?;
        if interfaces.is_empty() {
            return Err(BackendError::Unavailable(
                "wpa_supplicant is not managing a wireless interface".into(),
            ));
        }

        for path in interfaces {
            let mut args = HashMap::new();
            args.insert("Type", Value::from("active"));
            self.interface_proxy(path)
                .await?
                .scan(args)
                .await
                .map_err(dbus_error)?;
        }

        Ok(())
    }

    async fn get_networks(&self) -> Result<Vec<WifiNetwork>, BackendError> {
        let manager = self.manager_proxy().await?;
        let mut rows = NetworkRows::new();

        for adapter in manager.interfaces().await.map_err(dbus_error)? {
            let interface = self.interface_proxy(adapter.clone()).await?;
            let name = interface.ifname().await.map_err(dbus_error);
            let Some(name) = unless_gone(name)? else {
                continue;
            };
            let current_bss = unless_gone(interface.current_bss().await.map_err(dbus_error))?;
            let profiles = unless_gone(self.profiles(&interface).await)?.unwrap_or_default();

            let bss_paths = unless_gone(interface.bsses().await.map_err(dbus_error))?;
            let Some(bss_paths) = bss_paths else {
                continue;
            };
            for path in bss_paths {
                let connected = current_bss.as_ref() == Some(&path);
                let bss = self.bss_proxy(path.clone()).await?;
                let read = async {
                    Ok((
                        bss.wpa().await?,
                        bss.rsn().await?,
                        bss.privacy().await?,
                        bss.ssid().await?,
                        bss.signal().await?,
                    ))
                };
                let Some((wpa, rsn, privacy, ssid, signal)) =
                    unless_gone(read.await.map_err(dbus_error))?
                else {
                    continue;
                };
                let security = wpa_security(&wpa, &rsn, privacy);
                let profile = profiles
                    .iter()
                    .find(|(_, profile)| profile.belongs_to(&ssid, security))
                    .map(|(path, _)| path.clone());

                add_network(
                    &mut rows,
                    WifiNetwork {
                        ssid: String::from_utf8_lossy(&ssid).into_owned(),
                        ssid_bytes: ssid,
                        signal_strength: dbm_to_percentage(signal),
                        security,
                        secure: security.is_secure(),
                        connected,
                        objects: NetworkObjects {
                            adapter: adapter.clone(),
                            interface: name.clone(),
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
        _network: &WifiNetwork,
        _password: String,
        _cancel: &mut Cancel,
    ) -> Result<(), BackendError> {
        Err(cannot_connect())
    }

    async fn disconnect_network(&self, _network: &WifiNetwork) -> Result<(), BackendError> {
        Err(BackendError::Unavailable(
            "wpa_supplicant disconnection requests are not implemented yet".into(),
        ))
    }

    async fn forget_network(&self, network: &WifiNetwork) -> Result<(), BackendError> {
        let interface = self
            .interface_proxy(network.objects.adapter.clone())
            .await?;
        // wpa_supplicant gives the number of a removed profile to the next one it adds, so
        // the path alone does not prove that this is still the same profile.
        let profile = self
            .profiles(&interface)
            .await?
            .into_iter()
            .find(|(path, profile)| {
                Some(path) == network.objects.profile.as_ref()
                    && profile.belongs_to(&network.ssid_bytes, network.security)
            });
        let Some((path, _)) = profile else {
            return Err(no_saved_profile(network));
        };

        // On its own task, so that canceling cannot end it between the two calls. The
        // profile would then be gone, but back when wpa_supplicant starts again.
        let (backend, adapter) = (self.clone(), network.objects.adapter.clone());
        let remove = async move {
            let interface = backend.interface_proxy(adapter).await?;
            interface.remove_network(path).await.map_err(dbus_error)?;
            interface.save_config().await.map_err(dbus_error)
        };
        tokio::spawn(remove).await.map_err(generic_error)?
    }
}

pub fn cannot_connect() -> BackendError {
    BackendError::Unavailable("wpa_supplicant connection requests are not implemented yet".into())
}

/// What a saved profile can connect to.
#[derive(Debug, PartialEq, Eq)]
struct Profile {
    ssid: Vec<u8>,
    /// More than one if the profile allows it. A profile that does not set `key_mgmt`
    /// allows both WPA-Personal and WPA-Enterprise.
    security: Vec<WifiSecurity>,
}

impl Profile {
    fn from_properties(properties: &HashMap<String, OwnedValue>) -> Option<Self> {
        let text = |name: &str| String::try_from(properties.get(name)?.clone()).ok();

        Some(Self {
            ssid: configured_ssid(&text("ssid")?)?,
            security: text("key_mgmt")?
                .split_whitespace()
                .map(key_management_security)
                .collect(),
        })
    }

    fn belongs_to(&self, ssid: &[u8], security: WifiSecurity) -> bool {
        self.ssid == ssid && self.security.contains(&security)
    }
}

/// wpa_supplicant writes an SSID of printable ASCII in quotes, without escaping anything,
/// and every other SSID as bare hex digits.
fn configured_ssid(value: &str) -> Option<Vec<u8>> {
    if let Some(ssid) = value
        .strip_prefix('"')
        .and_then(|ssid| ssid.strip_suffix('"'))
    {
        return Some(ssid.into());
    }

    let digits = value
        .chars()
        .map(|digit| digit.to_digit(16).map(|digit| digit as u8))
        .collect::<Option<Vec<_>>>()?;
    let (pairs, rest) = digits.as_chunks::<2>();
    rest.is_empty()
        .then(|| pairs.iter().map(|[high, low]| high << 4 | low).collect())
}

fn dbm_to_percentage(dbm: i16) -> u8 {
    let percentage = (i32::from(dbm) + 100) * 100 / 60;
    percentage.clamp(0, 100) as u8
}

/// Follows iwd's `security_determine`, except that key management netui does not know is
/// `Unknown` instead of open.
fn wpa_security(
    wpa: &HashMap<String, OwnedValue>,
    rsn: &HashMap<String, OwnedValue>,
    privacy: bool,
) -> WifiSecurity {
    if wpa.is_empty() && rsn.is_empty() {
        return if privacy {
            WifiSecurity::Wep
        } else {
            WifiSecurity::Open
        };
    }

    let offered: Vec<_> = [wpa, rsn]
        .into_iter()
        .filter_map(|element| Vec::<String>::try_from(element.get("KeyMgmt")?.clone()).ok())
        .flatten()
        .map(|name| key_management_security(&name))
        .collect();
    [
        WifiSecurity::WpaPersonal,
        WifiSecurity::WpaEnterprise,
        WifiSecurity::Open,
    ]
    .into_iter()
    .find(|security| offered.contains(security))
    .unwrap_or(WifiSecurity::Unknown)
}

/// The security type of one key management name, as written in a scan result
/// (`wpa-psk-sha256`) or in a saved profile (`WPA-PSK-SHA256`).
fn key_management_security(name: &str) -> WifiSecurity {
    let name = name.to_ascii_uppercase();
    let is = |part: &str| name.split('-').any(|word| word == part);

    if is("PSK") || is("SAE") {
        WifiSecurity::WpaPersonal
    } else if is("EAP") || is("FILS") || is("IEEE8021X") {
        WifiSecurity::WpaEnterprise
    } else if name == "OWE" || name == "NONE" {
        // `NONE` is also used for WEP. wpa_supplicant hides the WEP keys that would tell,
        // so a saved WEP profile counts as open.
        WifiSecurity::Open
    } else {
        WifiSecurity::Unknown
    }
}

fn dbus_error(error: zbus::Error) -> BackendError {
    call_error("wpa_supplicant", error)
}

fn scan_in_progress(error: &BackendError) -> bool {
    matches!(error, BackendError::Operation(message) if message.contains("InProgress"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use zbus::zvariant::{OwnedValue, Value};

    use super::{configured_ssid, key_management_security, wpa_security};
    use crate::backend::WifiSecurity;

    #[test]
    fn reads_saved_names_the_way_wpa_supplicant_writes_them() {
        for (written, ssid) in [
            ("\"home\"", Some(&b"home"[..])),
            // Nothing is escaped, so these are ordinary characters.
            (r#""a\nb""#, Some(br"a\nb")),
            (r#"""quoted"""#, Some(br#""quoted""#)),
            ("636166c3a9", Some("café".as_bytes())),
            // The same digits in quotes are a name of their own.
            ("\"636166c3a9\"", Some(b"636166c3a9")),
            ("ff00", Some(b"\xff\x00")),
            ("fff", None),
            ("home", None),
        ] {
            assert_eq!(configured_ssid(written).as_deref(), ssid, "{written}");
        }
    }

    #[test]
    fn scan_results_and_profiles_name_security_the_same_way() {
        for (names, security) in [
            (
                &[
                    "wpa-psk",
                    "wpa-ft-psk",
                    "sae",
                    "ft-sae-ext-key",
                    "WPA-PSK",
                    "SAE",
                ][..],
                WifiSecurity::WpaPersonal,
            ),
            (
                &[
                    "wpa-eap",
                    "wpa-eap-suite-b-192",
                    "wpa-fils-sha256",
                    "FT-EAP",
                    "IEEE8021X",
                ],
                WifiSecurity::WpaEnterprise,
            ),
            (&["owe", "NONE"], WifiSecurity::Open),
            (&["wpa-none", "DPP"], WifiSecurity::Unknown),
        ] {
            for name in names {
                assert_eq!(key_management_security(name), security, "{name}");
            }
        }
    }

    #[test]
    fn a_scan_result_gets_the_security_type_iwd_would_give_it() {
        let offers = |names: &[&str]| -> HashMap<String, OwnedValue> {
            let value = Value::from(names.to_vec()).try_into().expect("no file");
            HashMap::from([("KeyMgmt".into(), value)])
        };
        let none = HashMap::new();

        assert_eq!(wpa_security(&none, &none, false), WifiSecurity::Open);
        assert_eq!(wpa_security(&none, &none, true), WifiSecurity::Wep);
        for (wpa, rsn, security) in [
            (none.clone(), offers(&["sae"]), WifiSecurity::WpaPersonal),
            (
                offers(&["wpa-psk"]),
                none.clone(),
                WifiSecurity::WpaPersonal,
            ),
            (
                none.clone(),
                offers(&["wpa-eap", "wpa-psk"]),
                WifiSecurity::WpaPersonal,
            ),
            (
                none.clone(),
                offers(&["wpa-eap"]),
                WifiSecurity::WpaEnterprise,
            ),
            (none.clone(), offers(&["owe"]), WifiSecurity::Open),
            // Protected in a way netui does not know, so it must not look open.
            (none.clone(), offers(&[]), WifiSecurity::Unknown),
        ] {
            assert_eq!(wpa_security(&wpa, &rsn, true), security, "{wpa:?} {rsn:?}");
        }
    }
}
