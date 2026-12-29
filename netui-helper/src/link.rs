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
    use proptest::prelude::*;
    use regex_syntax::hir::{Class, HirKind};

    use super::{InterfaceName, Ssid};
    use crate::{
        networkd::load_match,
        strategies::{character, config, text},
    };

    proptest! {
        #![proptest_config(config())]

        /// The rule once more, and what networkd makes of the names that are accepted.
        #[test]
        fn an_interface_name_is_accepted_exactly_if_the_rule_says_so(
            name in prop_oneof![
                "[A-Za-z0-9_.-]{0,17}",
                "0[xXoObB]?[0-9a-fA-F]{0,14}",
                "[0-9]{1,16}",
                "all|default|[.]{1,3}",
                text(17),
            ],
        ) {
            let (digits, radix) = match name.get(..2).map(str::to_ascii_lowercase).as_deref() {
                Some("0x") => (&name[2..], 16),
                Some("0o") => (&name[2..], 8),
                Some("0b") => (&name[2..], 2),
                _ => (&name[..], 10),
            };
            let is_number = !digits.starts_with('+') && u64::from_str_radix(digits, radix).is_ok();
            let is_reserved = ["", ".", "..", "all", "default"].contains(&name.as_str());
            let has_only_allowed = name
                .chars()
                .all(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '.' | '-'));
            let expected =
                has_only_allowed && name.chars().count() <= 15 && !is_reserved && !is_number;

            let accepted = InterfaceName::new(&name);

            prop_assert_eq!(accepted.is_ok(), expected, "{:?}", name);
            if let Ok(accepted) = accepted {
                prop_assert_eq!(accepted.as_str(), &name);
                let loaded = load_match(&format!("[Match]\nName=\nName={name}\n")).unwrap();
                prop_assert_eq!(loaded.names, [name]);
            }
        }

        /// Checked against the tables of Unicode, and against how systemd reads a file.
        #[test]
        fn an_ssid_is_accepted_exactly_if_the_rule_says_so(
            ssid in prop_oneof![
                prop::collection::vec(any::<u8>(), 0..=34),
                text(12).prop_map(String::into_bytes),
                // Without anything that is refused, most of the time.
                "[a-z \u{e9}\u{754c}]{0,34}".prop_map(String::into_bytes),
                (character(), 0..=33_usize)
                    .prop_map(|(c, count)| format!("{c}{}", "x".repeat(count)).into_bytes()),
            ],
        ) {
            let name = str::from_utf8(&ssid).ok();
            let expected = name.is_some_and(|name| {
                (1..=32).contains(&ssid.len())
                    && !has_any(r"\p{Cc}", name)
                    && !has_any(r"\p{Noncharacter_Code_Point}", name)
            });

            let accepted = Ssid::new(&ssid);

            prop_assert_eq!(accepted.is_ok(), expected, "{:?}", name);
            if let Ok(accepted) = accepted {
                prop_assert_eq!(accepted.as_str().as_bytes(), &ssid);
                let text = format!("[Match]\nName=wlan0\nOther={}.\n", accepted.as_str());
                prop_assert!(load_match(&text).is_some());
            }
        }
    }

    /// Whether `text` has a character of the class, according to the tables of `regex-syntax`.
    fn has_any(class: &str, text: &str) -> bool {
        let parsed = regex_syntax::parse(class).expect("a class");
        let HirKind::Class(Class::Unicode(class)) = parsed.kind() else {
            panic!("not a class of characters: {class}");
        };
        let ranges = class.ranges();
        text.chars().any(|c| {
            ranges
                .iter()
                .any(|range| (range.start()..=range.end()).contains(&c))
        })
    }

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
