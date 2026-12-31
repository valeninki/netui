use std::collections::HashMap;

use async_trait::async_trait;
use zbus::{
    Connection, OwnedObjectPath, OwnedVariant, Variant,
    names::{BusName, OwnedUniqueName},
    proxy,
    proxy::CacheProperties,
};

use super::{
    BackendError, NetworkRows, Passphrase, WifiBackend, add_network,
    bus::Cancel,
    call_error, generic_error, no_saved_profile,
    signals::{Changes, signals_from, subscribe},
    unless_gone,
    wifi_listener::WifiState,
};
use crate::model::{NetworkObjects, WifiNetwork, WifiSecurity, WifiService};

const WPA_SUPPLICANT_PATH: &str = "/fi/w1/wpa_supplicant1";
const MANAGER_INTERFACE: &str = "fi.w1.wpa_supplicant1";
const WPA_INTERFACE: &str = "fi.w1.wpa_supplicant1.Interface";

#[proxy(
    interface = "fi.w1.wpa_supplicant1",
    default_service = "fi.w1.wpa_supplicant1",
    default_path = "/fi/w1/wpa_supplicant1"
)]
trait WpaSupplicant {
    #[zbus(property)]
    fn interfaces(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
}

#[proxy(
    interface = "fi.w1.wpa_supplicant1.Interface",
    default_service = "fi.w1.wpa_supplicant1"
)]
trait WpaInterface {
    fn scan(&self, args: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;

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
    fn wpa(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;

    #[zbus(property, name = "RSN")]
    fn rsn(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
}

#[proxy(
    interface = "fi.w1.wpa_supplicant1.Network",
    default_service = "fi.w1.wpa_supplicant1"
)]
trait WpaNetwork {
    #[zbus(property, name = "Properties")]
    fn properties(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
}

// Every proxy is built for `service`, and with `CacheProperties::No`, as in `iwd.rs`.
#[derive(Clone)]
pub struct WpaSupplicantBackend {
    connection: Connection,
    /// The connection of the wpa_supplicant that was running.
    service: BusName<'static>,
}

impl WpaSupplicantBackend {
    pub(crate) fn new(connection: Connection, owner: OwnedUniqueName) -> Self {
        Self {
            connection,
            service: owner.into(),
        }
    }

    async fn manager_proxy(&self) -> Result<WpaSupplicantProxy<'_>, BackendError> {
        WpaSupplicantProxy::builder(&self.connection)
            .destination(&self.service)
            .path(WPA_SUPPLICANT_PATH)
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
            .destination(&self.service)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
    }

    async fn bss_proxy(&self, path: OwnedObjectPath) -> Result<WpaBssProxy<'_>, BackendError> {
        WpaBssProxy::builder(&self.connection)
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
    ) -> Result<WpaNetworkProxy<'_>, BackendError> {
        WpaNetworkProxy::builder(&self.connection)
            .destination(&self.service)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_error)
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
            args.insert("Type", Variant::from("active"));
            let interface = self.interface_proxy(path).await?;
            match interface.scan(args).await.map_err(dbus_error) {
                // It scans already. Nobody has checked in its source which name the error has
                // then, so this looks for the word.
                Err(BackendError::Reply { text, .. }) if text.contains("InProgress") => {
                    return Ok(());
                }
                result => result?,
            }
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
                        connected,
                        objects: NetworkObjects {
                            service: WifiService::WpaSupplicant,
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
        _passphrase: Passphrase,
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

    /// Whether the adapter of `network` still has a saved profile for a network of that name. Fails
    /// if one of them cannot be read.
    async fn has_saved_namesake(&self, network: &WifiNetwork) -> Result<bool, BackendError> {
        let adapter = network.objects.adapter.clone();
        let interface = self.interface_proxy(adapter).await?;
        for path in interface.networks().await.map_err(dbus_error)? {
            let saved = self.network_proxy(path).await?;
            let properties = saved.properties().await.map_err(dbus_error)?;
            if saved_ssid(&properties).as_ref() == Some(&network.ssid_bytes) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn adapter(&self, _interface: &str) -> Result<Option<OwnedObjectPath>, BackendError> {
        Ok(None)
    }

    async fn require_profile_support(&self, _sets_ip: bool) -> Result<(), BackendError> {
        Err(cannot_connect())
    }

    async fn require_connection(&self, _network: &WifiNetwork) -> Result<(), BackendError> {
        Err(BackendError::Unavailable(
            "netui needs iwd for the profiles of networks, and this one is connected through \
             wpa_supplicant"
                .into(),
        ))
    }

    async fn connected_ssid(&self, _interface: &str) -> Result<Option<Vec<u8>>, BackendError> {
        Err(BackendError::Unavailable("iwd is not running".into()))
    }

    /// Never `Off`: without an interface, the scan request fails and says so.
    async fn state(&self) -> Result<WifiState, BackendError> {
        match self.is_scan_running().await {
            Err(error) if error.is_timeout() => Err(error),
            scanning => Ok(WifiState::On {
                scanning: scanning.unwrap_or(false),
            }),
        }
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

    async fn changes(&self) -> Result<Changes, BackendError> {
        let rules = [
            (MANAGER_INTERFACE, "InterfaceAdded"),
            (MANAGER_INTERFACE, "InterfaceRemoved"),
            (WPA_INTERFACE, "ScanDone"),
            (WPA_INTERFACE, "BSSAdded"),
            (WPA_INTERFACE, "BSSRemoved"),
        ]
        .map(|(interface, member)| {
            signals_from(&self.service)
                .interface(interface)
                .member(member)
                .build()
        });
        subscribe(&self.connection, rules, |_| true)
            .await
            .map_err(dbus_error)
    }
}

fn cannot_connect() -> BackendError {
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
    fn from_properties(properties: &HashMap<String, OwnedVariant>) -> Option<Self> {
        Some(Self {
            ssid: saved_ssid(properties)?,
            security: text(properties, "key_mgmt")?
                .split_whitespace()
                .map(key_management_security)
                .collect(),
        })
    }

    fn belongs_to(&self, ssid: &[u8], security: WifiSecurity) -> bool {
        self.ssid == ssid && self.security.contains(&security)
    }
}

fn text(properties: &HashMap<String, OwnedVariant>, name: &str) -> Option<String> {
    String::try_from(properties.get(name)?.clone()).ok()
}

fn saved_ssid(properties: &HashMap<String, OwnedVariant>) -> Option<Vec<u8>> {
    configured_ssid(&text(properties, "ssid")?)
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
    wpa: &HashMap<String, OwnedVariant>,
    rsn: &HashMap<String, OwnedVariant>,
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use zbus::{OwnedVariant, Variant};

    use proptest::prelude::*;

    use super::{configured_ssid, key_management_security, wpa_security};
    use crate::{
        model::WifiSecurity,
        strategies::{config, text},
    };

    /// `wpa_config_write_string` of wpa_supplicant.
    fn written(ssid: &[u8]) -> String {
        if ssid.iter().all(|byte| (32..127).contains(byte)) {
            format!("\"{}\"", String::from_utf8_lossy(ssid))
        } else {
            ssid.iter().map(|byte| format!("{byte:02x}")).collect()
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn any_saved_name_is_read_back(
            ssid in prop_oneof![
                prop::collection::vec(any::<u8>(), 0..=32),
                r"[ -\x7e]{0,32}".prop_map(String::into_bytes),
            ],
        ) {
            prop_assert_eq!(configured_ssid(&written(&ssid)), Some(ssid));
        }

        #[test]
        fn a_value_that_is_no_name_has_no_bytes(
            value in prop_oneof![text(12), "[0-9a-fA-F]{0,6}"],
        ) {
            if let Some(ssid) = configured_ssid(&value) {
                let quoted = [&b"\""[..], &ssid, b"\""].concat() == value.as_bytes();
                let hex = written_in_hex(&ssid) == value.to_lowercase();
                prop_assert!(quoted || hex, "{:?}", value);
            }
        }
    }

    fn written_in_hex(ssid: &[u8]) -> String {
        ssid.iter().map(|byte| format!("{byte:02x}")).collect()
    }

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
        let offers = |names: &[&str]| -> HashMap<String, OwnedVariant> {
            let value = Variant::from(names.to_vec()).try_into().expect("no file");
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
