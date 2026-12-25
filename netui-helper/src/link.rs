//! The names in the `[Match]` section.
//!
//! These decide which connections a profile applies to, so a mistake is worse than no
//! profile. If networkd drops a `Name=` or `SSID=` line, it goes on without that condition,
//! and the profile applies to other networks too. Names it would drop are refused here.

use crate::Invalid;

/// What a profile applies to.
///
/// A Wi-Fi link always has an SSID. Without one, its profile would apply to every network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    Ethernet {
        interface: InterfaceName,
    },
    Wifi {
        interface: InterfaceName,
        ssid: Ssid,
    },
}

impl Link {
    pub fn interface(&self) -> &InterfaceName {
        let (Self::Ethernet { interface } | Self::Wifi { interface, .. }) = self;
        interface
    }
}

/// A kernel interface name that networkd accepts in `Name=` and takes literally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceName(String);

impl InterfaceName {
    /// The kernel's limit.
    const MAX_LENGTH: usize = 15;

    pub fn new(name: &str) -> Result<Self, Invalid> {
        let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte);

        let reason = if name.is_empty() {
            "it is empty"
        } else if name.len() > Self::MAX_LENGTH {
            "it is longer than 15 characters"
        } else if !name.bytes().all(is_allowed) {
            "only A-Z, a-z, 0-9, \"_\", \".\" and \"-\" are allowed"
        } else if matches!(name, "." | ".." | "all" | "default") {
            "systemd-networkd does not accept this name"
        } else if is_number(name) {
            "systemd-networkd does not accept a number as a name"
        } else {
            return Ok(Self(name.into()));
        };

        Err(Invalid::InterfaceName {
            name: name.into(),
            reason,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// networkd takes numbers for interface indexes, also hexadecimal, octal and binary ones. It
/// accepts a few that are zero or too large, but those are not worth telling apart.
fn is_number(name: &str) -> bool {
    let (digits, radix) = match name.as_bytes() {
        [b'0', b'x' | b'X', digits @ ..] => (digits, 16),
        [b'0', b'o' | b'O', digits @ ..] => (digits, 8),
        [b'0', b'b' | b'B', digits @ ..] => (digits, 2),
        digits => (digits, 10),
    };

    !digits.is_empty()
        && digits
            .iter()
            .all(|digit| char::from(*digit).is_digit(radix))
}

/// The name of a Wi-Fi network that can be written to a file and matched by networkd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ssid(String);

impl Ssid {
    /// The limit of the Wi-Fi standard, in bytes.
    const MAX_LENGTH: usize = 32;

    pub fn new(ssid: &[u8]) -> Result<Self, Invalid> {
        let refuse = |reason| {
            Err(Invalid::Ssid {
                name: String::from_utf8_lossy(ssid).into_owned(),
                reason,
            })
        };

        if ssid.is_empty() {
            return refuse("it is empty");
        }
        if ssid.len() > Self::MAX_LENGTH {
            return refuse("it is longer than 32 bytes");
        }
        let Ok(name) = str::from_utf8(ssid) else {
            return refuse("it is not valid UTF-8");
        };
        if name.contains(char::is_control) {
            return refuse("it contains a control character");
        }
        if name.contains(is_noncharacter) {
            return refuse(
                "it contains a Unicode noncharacter, and systemd-networkd ignores files with one",
            );
        }

        Ok(Self(name.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Code points that Unicode reserves for internal use. They are valid UTF-8, but systemd
/// refuses a whole file that contains one.
fn is_noncharacter(character: char) -> bool {
    matches!(character, '\u{fdd0}'..='\u{fdef}') || u32::from(character) & 0xfffe == 0xfffe
}

#[cfg(test)]
mod tests {
    use super::{InterfaceName, Ssid};

    fn interface_error(name: &str) -> String {
        InterfaceName::new(name).expect_err(name).to_string()
    }

    fn ssid_error(ssid: &[u8]) -> String {
        Ssid::new(ssid).expect_err("a refused SSID").to_string()
    }

    #[test]
    fn ordinary_interface_names_are_accepted() {
        for name in [
            "wlan0",
            "enp34s0",
            "a.b-c_d",
            "abcdefghijklmno",
            // Close to the refused ones, but networkd keeps them.
            "All",
            "all.",
            "...",
            "-5",
            "1e5",
            "0x",
            "0xg",
            "0b2",
            "0o8",
        ] {
            assert_eq!(InterfaceName::new(name).expect(name).as_str(), name);
        }
    }

    #[test]
    fn interface_names_that_networkd_reads_as_numbers_are_refused() {
        for name in [
            "123",
            "0",
            "007",
            "08",
            "123456789012345",
            "0x10",
            "0X1f",
            "0b1",
            "0B1",
            "0o7",
            "0O7",
            "0x7fffffff",
        ] {
            assert_eq!(
                interface_error(name),
                format!(
                    "Interface name {name:?} cannot have a profile: \
                     systemd-networkd does not accept a number as a name"
                )
            );
        }
    }

    #[test]
    fn interface_names_that_networkd_reserves_are_refused() {
        for name in [".", "..", "all", "default"] {
            assert_eq!(
                interface_error(name),
                format!(
                    "Interface name {name:?} cannot have a profile: \
                     systemd-networkd does not accept this name"
                )
            );
        }
    }

    #[test]
    fn interface_names_cannot_carry_patterns_paths_or_lines() {
        for name in [
            "wlan*",
            "wlan?",
            "[a]",
            "!wlan0",
            "wlan0 eth0",
            "a/b",
            "a\\b",
            "a\"b",
            "wlan0\nSSID=",
            "a\0",
            "wlané",
            "a:1",
        ] {
            assert!(interface_error(name).contains("only A-Z"), "{name:?}");
        }
        assert!(interface_error("").ends_with("it is empty"));
        assert!(interface_error("abcdefghijklmnop").ends_with("longer than 15 characters"));
    }

    #[test]
    fn ssids_of_1_to_32_bytes_are_accepted() {
        for ssid in ["a", " ", "Home", "\"", "caf\u{e9}", &"x".repeat(32)] {
            assert_eq!(Ssid::new(ssid.as_bytes()).expect(ssid).as_str(), ssid);
        }
        assert!(ssid_error(b"").ends_with("it is empty"));
        assert!(ssid_error(&[b'x'; 33]).ends_with("it is longer than 32 bytes"));
        // 17 characters, but 34 bytes.
        assert!(ssid_error("\u{e9}".repeat(17).as_bytes()).ends_with("it is longer than 32 bytes"));
    }

    #[test]
    fn ssids_that_are_not_text_are_refused() {
        assert_eq!(
            ssid_error(b"caf\xe9"),
            "Network name \"caf\u{fffd}\" cannot have a profile: it is not valid UTF-8"
        );
        // A surrogate and an overlong slash.
        assert!(ssid_error(b"\xed\xa0\x80").ends_with("it is not valid UTF-8"));
        assert!(ssid_error(b"\xc0\xaf").ends_with("it is not valid UTF-8"));
    }

    #[test]
    fn ssids_with_control_characters_are_refused() {
        for code in (0x00..=0x1f).chain(0x7f..=0x9f) {
            let ssid = format!("a{}b", char::from_u32(code).unwrap());
            assert!(
                ssid_error(ssid.as_bytes()).ends_with("it contains a control character"),
                "U+{code:04X}"
            );
        }
        assert_eq!(
            ssid_error(b"Home\"\nDHCP=no"),
            "Network name \"Home\\\"\\nDHCP=no\" cannot have a profile: \
             it contains a control character"
        );
    }

    #[test]
    fn ssids_with_noncharacters_are_refused() {
        let in_every_plane = (0..=0x10).flat_map(|plane| {
            let end = plane << 16;
            [end | 0xfffe, end | 0xffff]
        });
        for code in (0xfdd0..=0xfdef).chain(in_every_plane) {
            let ssid = format!("a{}b", char::from_u32(code).unwrap());
            assert_eq!(
                ssid_error(ssid.as_bytes()),
                format!(
                    "Network name \"a\\u{{{code:x}}}b\" cannot have a profile: it contains a \
                     Unicode noncharacter, and systemd-networkd ignores files with one"
                )
            );
        }

        // Their neighbors, among them the replacement character and the byte order mark.
        for character in ['\u{fdcf}', '\u{fdf0}', '\u{fffd}', '\u{feff}', '\u{1fffd}'] {
            assert!(Ssid::new(character.to_string().as_bytes()).is_ok());
        }
    }
}
