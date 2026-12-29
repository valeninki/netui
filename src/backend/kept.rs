//! The DNS-over-TLS mode that netui leaves on a link that networkd does not manage, because the
//! user has kept it.
//!
//! resolved knows nothing about Wi-Fi networks. It goes on with the mode on every one of them,
//! also after netui has ended. The next netui could not tell it from a mode that the user has
//! set with `resolvectl`, so netui writes down which one is its own, and for which network.
//!
//! What is written down can be outdated. It only counts while the link still has the mode, see
//! [`KeptMode::find`].

use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
};

use serde_json::{Value, json};

use super::{
    BackendError,
    bus::Bus,
    resolved::{DnsLink, LinkMode},
};

/// The file of a link has this and the name of the interface as its name.
const PREFIX: &str = "kept-dot-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptMode {
    /// If the interface is removed and comes back, it has another one, and no mode.
    pub ifindex: i32,
    /// The name of the network that the mode is for, as it was broadcast.
    pub ssid: Vec<u8>,
    pub mode: LinkMode,
    /// The mode from before netui changed it for any network.
    pub original: LinkMode,
}

impl KeptMode {
    fn parse(text: &str) -> Option<Self> {
        let text: Value = serde_json::from_str(text).ok()?;
        let mode = |key: &str| LinkMode::parse(text.get(key)?.as_str()?);
        Some(Self {
            ifindex: text.get("ifindex")?.as_i64()?.try_into().ok()?,
            ssid: parse_ssid(&text)?,
            mode: mode("mode")?,
            original: mode("original")?,
        })
    }

    fn to_text(&self) -> String {
        json!({
            "ifindex": self.ifindex,
            "ssid": self.ssid,
            "mode": self.mode.as_str(),
            "original": self.original.as_str(),
        })
        .to_string()
    }

    /// What is written down for `interface`, whether or not the link still has it.
    pub fn written(bus: &Bus, interface: &str) -> Option<Self> {
        let directory = bus.markers().ok()?;
        let text = fs::read_to_string(directory.join(format!("{PREFIX}{interface}"))).ok()?;
        Self::parse(&text)
    }

    /// The mode that netui has left on `interface`, if the link still has it.
    pub async fn find(bus: &Bus, interface: &str) -> Result<Option<Self>, BackendError> {
        // Usually, there is no such file, and resolved need not be asked.
        let Some(kept) = Self::written(bus, interface) else {
            return Ok(None);
        };
        let link = DnsLink::open(bus, interface).await?;
        let is_there = link.ifindex() == kept.ifindex && link.is_set_to(kept.mode).await?;
        Ok(is_there.then_some(kept))
    }

    /// The interfaces that have a mode of `ssid`, according to what is written down. See
    /// [`Self::find`] for whether that still holds.
    pub fn interfaces(bus: &Bus, ssid: &[u8]) -> Vec<String> {
        // Usually, there is no such directory.
        let directory = bus.markers().and_then(fs::read_dir);
        let entries = directory.into_iter().flatten();
        entries
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let name = entry.file_name();
                let interface = name.to_str()?.strip_prefix(PREFIX)?;
                let kept = Self::parse(&fs::read_to_string(entry.path()).ok()?)?;
                // The mode of an interface that is gone is gone as well.
                let is_there = bus.links().join(interface).exists();
                (kept.ssid == ssid && is_there).then(|| interface.into())
            })
            .collect()
    }

    /// Replaces what was written down for `interface`.
    pub fn write(&self, bus: &Bus, interface: &str) -> io::Result<()> {
        let directory = bus.markers()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        // Renamed once it is complete, so that a crash leaves the old one or the new one.
        let unfinished = directory.join(format!(".{PREFIX}{interface}"));
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&unfinished)?
            .write_all(self.to_text().as_bytes())?;
        fs::rename(unfinished, directory.join(format!("{PREFIX}{interface}")))
    }

    /// To be called once `interface` has no mode of netui's any more.
    pub fn forget(bus: &Bus, interface: &str) {
        if let Ok(directory) = bus.markers() {
            // If this fails, the file is outdated, which does no harm.
            let _ = fs::remove_file(directory.join(format!("{PREFIX}{interface}")));
        }
    }
}

/// The name of the network in a file of this module or of [`super::unkept`], as bytes.
pub(super) fn parse_ssid(text: &Value) -> Option<Vec<u8>> {
    let bytes = text.get("ssid")?.as_array()?.iter();
    bytes.map(|byte| byte.as_u64()?.try_into().ok()).collect()
}

#[cfg(test)]
pub(super) mod tests {
    use proptest::prelude::*;

    use super::{KeptMode, LinkMode};
    use crate::strategies::{config, edited, text};

    pub fn link_mode() -> impl Strategy<Value = LinkMode> {
        prop::sample::select(&["", "no", "opportunistic", "yes"][..])
            .prop_map(|mode| LinkMode::parse(mode).expect("a mode"))
    }

    fn kept_mode() -> impl Strategy<Value = KeptMode> {
        let ssid = prop::collection::vec(any::<u8>(), 0..=32);
        (any::<i32>(), ssid, link_mode(), link_mode()).prop_map(
            |(ifindex, ssid, mode, original)| KeptMode {
                ifindex,
                ssid,
                mode,
                original,
            },
        )
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn any_kept_mode_is_read_back(kept in kept_mode()) {
            prop_assert_eq!(KeptMode::parse(&kept.to_text()), Some(kept));
        }

        /// None of these may end netui. What they say is checked against the link anyway.
        #[test]
        fn a_file_with_anything_in_it_can_be_read(
            text in prop_oneof![
                text(40),
                kept_mode().prop_flat_map(|kept| edited(kept.to_text())),
            ],
        ) {
            let _ = KeptMode::parse(&text);
        }
    }

    #[test]
    fn only_a_complete_file_counts() {
        let kept = KeptMode {
            ifindex: 3,
            // An SSID need not be text.
            ssid: vec![b'"', 0xff, b'\n'],
            mode: LinkMode::parse("no").expect("a mode"),
            original: LinkMode::UNSET,
        };
        assert_eq!(KeptMode::parse(&kept.to_text()), Some(kept));

        for text in [
            "",
            "{}",
            r#"{"ifindex":3,"ssid":[104],"mode":"no"}"#,
            r#"{"ifindex":3,"ssid":[256],"mode":"no","original":""}"#,
            r#"{"ifindex":3,"ssid":"home","mode":"no","original":""}"#,
            r#"{"ifindex":3,"ssid":[104],"mode":"maybe","original":""}"#,
            r#"{"ifindex":3,"ssid":[104],"mode":"no","orig"#,
        ] {
            assert_eq!(KeptMode::parse(text), None, "{text}");
        }
    }
}
