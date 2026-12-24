//! Makes text from outside netui safe to show on a terminal.
//!
//! SSIDs, interface names and D-Bus error messages are chosen by others: anyone in radio
//! range can pick an SSID. The result is for display only. Networks and interfaces must
//! still be identified by the raw value, because two names can look the same here.

/// Shown in place of a character that must not reach the terminal.
pub const REPLACEMENT: char = '\u{fffd}';

const ZERO_WIDTH_NON_JOINER: char = '\u{200c}';
const ZERO_WIDTH_JOINER: char = '\u{200d}';

/// Replaces every character that could control the terminal, reorder the text around it or
/// hide in it.
///
/// Characters are replaced one for one rather than removed. The rest of an escape sequence
/// is harmless text without its introducer, and leaving it visible keeps `"Home\x1b[m"`
/// from passing for `"Home"`.
pub fn sanitize(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut previous = None;
    let mut characters = value.chars().peekable();

    while let Some(character) = characters.next() {
        let safe = if is_joiner(character) {
            joins_script(previous) && joins_script(characters.peek().copied())
        } else {
            !is_unsafe(character)
        };
        output.push(if safe { character } else { REPLACEMENT });
        previous = Some(character);
    }

    output
}

/// Persian, Indic scripts and emoji need joiners, so they are kept between two visible
/// non-ASCII characters. Anywhere else they only make look-alike names.
fn is_joiner(character: char) -> bool {
    matches!(character, ZERO_WIDTH_NON_JOINER | ZERO_WIDTH_JOINER)
}

fn joins_script(neighbor: Option<char>) -> bool {
    neighbor.is_some_and(|character| {
        !character.is_ascii() && !is_joiner(character) && !is_unsafe(character)
    })
}

fn is_unsafe(character: char) -> bool {
    // C0, DEL and C1. This covers ESC, BEL, newlines and the one-character CSI and OSC.
    character.is_control()
        || matches!(
            character,
            // Bidirectional marks, embeddings, overrides and isolates.
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            // Line and paragraph separators.
            | '\u{2028}' | '\u{2029}'
            // Invisible: soft hyphen, Mongolian vowel separator, zero-width space, word
            // joiner and invisible operators, deprecated format characters, byte order
            // mark, interlinear annotations and tags.
            | '\u{00ad}' | '\u{180e}' | '\u{200b}' | '\u{2060}'..='\u{2065}'
            | '\u{206a}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
        )
}

#[cfg(test)]
mod tests {
    use super::{is_unsafe, sanitize};

    #[test]
    fn escape_sequences_lose_their_introducer_and_stay_visible() {
        for (raw, shown) in [
            // CSI color, clear screen and cursor movement.
            ("\x1b[31mred\x1b[0m", "�[31mred�[0m"),
            ("\x1b[2J\x1b[H", "�[2J�[H"),
            // OSC title and clipboard, ended by BEL or ST.
            ("a\x1b]0;owned\x07b", "a�]0;owned�b"),
            ("\x1b]52;c;cm0=\x1b\\", "�]52;c;cm0=�\\"),
            // Unterminated sequences do not swallow what follows.
            ("Home\x1b]0; is gone", "Home�]0; is gone"),
            ("Home\x1b[", "Home�["),
            ("Home\x1b", "Home�"),
            // DCS and a full reset.
            ("\x1bPq\x1b\\", "�Pq�\\"),
            ("\x1bc", "�c"),
            // The same sequences with C1 introducers.
            ("\u{9b}31mred", "�31mred"),
            ("\u{9d}0;owned\u{9c}", "�0;owned�"),
        ] {
            assert_eq!(sanitize(raw), shown, "{raw:?}");
        }
    }

    #[test]
    fn every_c0_and_c1_control_is_replaced() {
        for code in (0x00..=0x1f).chain(0x7f..=0x9f) {
            let character = char::from_u32(code).unwrap();
            assert_eq!(sanitize(&format!("a{character}b")), "a�b", "U+{code:04X}");
        }
    }

    #[test]
    fn line_breaks_do_not_split_or_shorten_the_text() {
        assert_eq!(sanitize("first\nsecond"), "first�second");
        assert_eq!(sanitize("first\r\nsecond"), "first��second");
        assert_eq!(sanitize("a\u{85}b\u{2028}c\u{2029}d"), "a�b�c�d");
    }

    #[test]
    fn every_bidirectional_control_is_replaced() {
        for character in ['\u{61c}', '\u{200e}', '\u{200f}']
            .into_iter()
            .chain('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}')
        {
            assert_eq!(sanitize(&format!("a{character}b")), "a�b", "{character:?}");
        }
    }

    #[test]
    fn invisible_characters_cannot_make_a_look_alike_name() {
        for character in [
            '\u{ad}',
            '\u{180e}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{2060}',
            '\u{feff}',
            '\u{e0041}',
        ] {
            for raw in [
                format!("{character}Home"),
                format!("Ho{character}me"),
                format!("Home{character}"),
            ] {
                assert_ne!(sanitize(&raw), "Home", "{raw:?}");
                assert_eq!(sanitize(&raw).replace('�', ""), "Home", "{raw:?}");
            }
        }
    }

    #[test]
    fn ordinary_names_are_unchanged() {
        for name in [
            "",
            "Home-5G_ext (2.4 GHz)",
            "Café Zürich",
            // The accent is a combining character.
            "Cafe\u{301}",
            "Кофейня",
            "Καφενείο",
            "İstanbul Şişli",
            "咖啡店",
            "カフェ",
            "커피숍",
            "ร้านกาแฟ",
            // Right-to-left text without explicit controls.
            "בית קפה",
            "مقهى",
            // Persian with a non-joiner, Sinhala with a joiner.
            "خانه\u{200c}ها",
            "ශ\u{dca}\u{200d}ර\u{dd3}",
            // Emoji with a variation selector, a skin tone, a flag and joiners.
            "☕\u{fe0f} 👍🏽 🇹🇷",
            "👩\u{200d}👧 ❤\u{fe0f}\u{200d}🔥",
        ] {
            assert_eq!(sanitize(name), name);
        }
    }

    #[test]
    fn sanitizing_twice_changes_nothing_more() {
        for raw in [
            "evil\x1b]0;owned\x07",
            "é\u{202e}\u{200d}é",
            "é\u{200d}\u{200d}é",
            "é\u{200d}\x1b",
            "👩\u{200d}👧",
        ] {
            let once = sanitize(raw);
            assert!(!once.contains(is_unsafe), "{raw:?}");
            assert_eq!(once.chars().count(), raw.chars().count(), "{raw:?}");
            assert_eq!(sanitize(&once), once, "{raw:?}");
        }
    }
}
