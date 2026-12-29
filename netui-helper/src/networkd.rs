//! How networkd reads a `[Match]` section, for tests only.
//!
//! Follows `config_parse`, `config_parse_match_strv`, `config_parse_match_ifnames` and
//! `net_condition_test_strv` of systemd 262. The cases in [`tests`] are what the parser of an
//! installed systemd 262.2 did with the same lines.

use std::ffi::CString;

/// The conditions that are left. An empty list is no condition: it matches everything.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Match {
    pub names: Vec<String>,
    pub ssids: Vec<String>,
}

impl Match {
    pub fn matches_name(&self, name: &str) -> bool {
        self.names.is_empty()
            || self
                .names
                .iter()
                .any(|pattern| fits(pattern.as_bytes(), name.as_bytes()))
    }

    pub fn matches_ssid(&self, ssid: &str) -> bool {
        self.ssids.is_empty()
            || self.ssids.iter().any(|pattern| {
                assert!(!pattern.starts_with('!'), "an inverted pattern");
                fits(pattern.as_bytes(), ssid.as_bytes())
            })
    }
}

/// `None` if networkd ignores the whole file.
///
/// Lines that continue on the next one are not supported. A written line cannot end in a
/// backslash.
pub fn load_match(text: &str) -> Option<Match> {
    let mut loaded = Match::default();
    let mut section = "";

    for line in text.split('\n') {
        assert!(!line.ends_with('\\'), "a continued line");
        let line = line.trim_matches(WHITESPACE);
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.contains(is_refused) {
            return None;
        }
        if let Some(header) = line.strip_prefix('[') {
            section = header.strip_suffix(']')?;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim_matches(WHITESPACE);
        match (section, key.trim_matches(WHITESPACE)) {
            ("Match", "Name") if value.is_empty() => loaded.names.clear(),
            ("Match", "Name") => loaded.names.extend(
                value
                    .split(WHITESPACE)
                    .filter(|name| is_interface_name(name))
                    .map(str::to_owned),
            ),
            ("Match", "SSID") if value.is_empty() => loaded.ssids.clear(),
            ("Match", "SSID") => add_words(value, &mut loaded.ssids),
            _ => {}
        }
    }

    Some(loaded)
}

const WHITESPACE: [char; 4] = [' ', '\t', '\n', '\r'];

/// `unichar_is_valid`, for what a `char` can hold.
fn is_refused(character: char) -> bool {
    let code = u32::from(character);
    (0xfdd0..=0xfdef).contains(&code) || code % 0x1_0000 >= 0xfffe
}

/// `extract_first_word` with `EXTRACT_UNQUOTE | EXTRACT_RETAIN_ESCAPE`, until the line ends or
/// has an open quote. Words before the open quote are kept.
fn add_words(value: &str, words: &mut Vec<String>) {
    let mut word: Option<String> = None;
    let mut quote = None;

    for character in value.chars() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (Some(_), _) => word.get_or_insert_default().push(character),
            (None, '"' | '\'') => {
                quote = Some(character);
                word.get_or_insert_default();
            }
            (None, _) if WHITESPACE.contains(&character) => words.extend(word.take()),
            (None, _) => word.get_or_insert_default().push(character),
        }
    }

    if quote.is_none() {
        words.extend(word);
    }
}

/// `ifname_valid_full` with `IFNAME_VALID_ALTERNATIVE`.
fn is_interface_name(name: &str) -> bool {
    let index = match name.get(..2) {
        Some("0x" | "0X") => i32::from_str_radix(&name[2..], 16),
        Some("0o" | "0O") => i32::from_str_radix(&name[2..], 8),
        Some("0b" | "0B") => i32::from_str_radix(&name[2..], 2),
        _ => name.parse(),
    };

    !name.is_empty()
        && name.len() < 128
        && !index.is_ok_and(|index| index > 0)
        && !matches!(name, "." | ".." | "all" | "default")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !b":/%".contains(&byte))
        && !name.bytes().all(|byte| byte.is_ascii_digit())
}

/// What [`fits`] stands in for. networkd calls it without flags as well.
pub fn glibc_fits(pattern: &str, name: &str) -> bool {
    let [pattern, name] = [pattern, name].map(|text| CString::new(text).expect("no zero byte"));
    // SAFETY: both are strings that end in a zero byte and outlive the call.
    unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), 0) == 0 }
}

/// `fnmatch` without flags. Character classes such as `[:alpha:]` are not supported.
fn fits(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern, name) {
        ([], _) => name.is_empty(),
        ([b'*', rest @ ..], _) => (0..=name.len()).any(|skipped| fits(rest, &name[skipped..])),
        ([b'\\', escaped, rest @ ..], [first, others @ ..]) => {
            escaped == first && fits(rest, others)
        }
        ([b'\\'], _) => false,
        ([b'?', rest @ ..], [_, others @ ..]) => fits(rest, others),
        ([b'[', set @ ..], [first, others @ ..]) => match in_set(set, *first) {
            Some((is_in_set, rest)) => is_in_set && fits(rest, others),
            None => *first == b'[' && fits(set, others),
        },
        ([literal, rest @ ..], [first, others @ ..]) => literal == first && fits(rest, others),
        (_, []) => false,
    }
}

/// Whether the set that starts after `[` has `byte`, and what follows the set. `None` if the
/// set never ends, which makes the `[` an ordinary character.
fn in_set(set: &[u8], byte: u8) -> Option<(bool, &[u8])> {
    let (is_inverted, mut rest) = match set {
        [b'!' | b'^', rest @ ..] => (true, rest),
        _ => (false, set),
    };
    let mut is_member = false;
    let mut is_first = true;

    loop {
        if let [b']', rest @ ..] = rest
            && !is_first
        {
            return Some((is_member != is_inverted, rest));
        }
        let (from, after) = member(rest)?;
        rest = after;
        let mut to = from;
        if let [b'-', end @ ..] = after
            && !end.starts_with(b"]")
        {
            (to, rest) = member(end)?;
        }
        is_member |= (from..=to).contains(&byte);
        is_first = false;
    }
}

/// The next character of a set, which can be escaped, and what follows.
fn member(set: &[u8]) -> Option<(u8, &[u8])> {
    match set {
        [b'\\', escaped, rest @ ..] => Some((*escaped, rest)),
        [character, rest @ ..] => Some((*character, rest)),
        [] => None,
    }
}

mod tests {
    use proptest::prelude::*;

    use super::{Match, fits, glibc_fits, load_match};
    use crate::strategies::config;

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn a_pattern_fits_what_it_fits_in_glibc(
            pattern in r"([ab*?\\!-]|\[|\]|\[[!^]?[ab-]{1,3}\]){0,4}",
            name in prop_oneof!["[ab]{0,3}", r"[ab*?\\\[\]!-]{0,4}"],
        ) {
            let expected = glibc_fits(&pattern, &name);
            prop_assert_eq!(fits(pattern.as_bytes(), name.as_bytes()), expected);
        }
    }

    fn ssids(value: &str) -> Vec<String> {
        load_match(&format!("[Match]\nSSID=\nSSID={value}\n"))
            .expect("a file that is loaded")
            .ssids
    }

    /// The rule that the design had at first: only the pattern characters are escaped.
    #[test]
    fn a_bare_double_quote_drops_the_line_or_matches_another_network() {
        for dropped in [
            r#""one"quote""#,
            r#"""""#,
            r#""'"'"'""#,
            r#""\\"""#,
            // A backslash before the quote does not help.
            r#""one\"quote""#,
            r#""\"""#,
            r#""\\\"""#,
        ] {
            assert!(ssids(dropped).is_empty(), "{dropped}");
        }
        assert!(Match::default().matches_ssid("any network"));

        assert_eq!(ssids(r#""x" "Home""#), ["x", "Home"]);
        assert_eq!(ssids(r#""x\" \"Home""#), ["x\\", "\\Home"]);
        assert_eq!(ssids(r#""say "hi"""#), ["say hi"]);
        assert_eq!(ssids(r#""""""#), [""]);
    }

    #[test]
    fn a_noncharacter_makes_networkd_ignore_the_file() {
        for character in ['\u{fffe}', '\u{fdd0}', '\u{1fffe}'] {
            let text = format!("[Match]\nName=wlan0\nSSID=\"a{character}b\"\n");
            assert_eq!(load_match(&text), None, "{character:?}");
        }
    }

    #[test]
    fn some_interface_names_drop_the_line() {
        let names = |name: &str| load_match(&format!("[Match]\nName=\nName={name}\n"));

        for dropped in [
            "123",
            "0",
            "00",
            "007",
            "all",
            "default",
            ".",
            "..",
            "123456789012345",
            "0x10",
            "0X1f",
            "0b1",
            "0B1",
            "0o7",
            "0O7",
            "0x7fffffff",
        ] {
            assert_eq!(names(dropped), Some(Match::default()), "{dropped}");
        }
        for kept in [
            "wlan0",
            "a.b-c_d",
            "0x",
            "0x0",
            "0xg",
            "0b2",
            "0o8",
            "0xffffffff",
            "-5",
            "1e5",
            "...",
            "All",
        ] {
            assert_eq!(names(kept).unwrap().names, [kept]);
        }
    }

    #[test]
    fn an_unescaped_pattern_matches_other_names() {
        for (pattern, name, expected) in [
            ("*", "Home", true),
            ("H?me", "Home", true),
            ("[GH]ome", "Home", true),
            ("[!H]ome", "Home", false),
            ("[a-z]ome", "home", true),
            ("[Home", "[Home", true),
            (r"\*", "*", true),
            (r"\*", "Home", false),
            ("Home", "Home2", false),
        ] {
            let loaded = Match {
                ssids: vec![pattern.into()],
                ..Match::default()
            };
            assert_eq!(loaded.matches_ssid(name), expected, "{pattern} {name}");
        }
    }
}
