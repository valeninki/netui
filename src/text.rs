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
    // The last character that was kept, `None` if it was replaced or there was none.
    let mut previous = None;
    let mut characters = value.chars().peekable();

    while let Some(character) = characters.next() {
        let next = characters.peek().copied();
        let safe = if is_joiner(character) {
            joins_script(previous) && joins_script(next)
        } else if is_variation_selector(character) {
            selector_has_effect(previous, character, next)
        } else {
            !is_unsafe(character)
        };
        output.push(if safe { character } else { REPLACEMENT });
        previous = safe.then_some(character);
    }

    output
}

/// Persian, Indic scripts and emoji need joiners, so they are kept between two visible
/// non-ASCII characters. Anywhere else they only make look-alike names. A variation selector
/// that was kept counts as a visible character: emoji such as heart on fire need it.
fn is_joiner(character: char) -> bool {
    matches!(character, ZERO_WIDTH_NON_JOINER | ZERO_WIDTH_JOINER)
}

fn joins_script(neighbor: Option<char>) -> bool {
    neighbor.is_some_and(|character| {
        !character.is_ascii() && !is_joiner(character) && !is_unsafe(character)
    })
}

fn is_variation_selector(character: char) -> bool {
    matches!(character, '\u{fe00}'..='\u{fe0f}')
}

/// A variation selector changes how the character before it is drawn. Anywhere else it is
/// invisible and only makes look-alike names, so it is kept only:
///
/// - after a kept non-ASCII character that is not a selector or a joiner, for emoji, CJK and
///   other scripts with variants. Not after Latin, Greek, Cyrillic and what is below U+0530
///   (without U+00A9 and U+00AE, which are emoji too): their letters have no variants;
/// - as U+FE0F between an ASCII digit, `#` or `*` and U+20E3, the keycap emoji.
///
/// What is left looks the same as the name without the selector: letters of the scripts above
/// U+0530 (Arabic, Hebrew, Indic and others), and Hangul and CJK, where an unknown variant
/// draws like the plain character.
fn selector_has_effect(previous: Option<char>, selector: char, next: Option<char>) -> bool {
    match previous {
        None => false,
        Some(base) if base.is_ascii() => {
            selector == '\u{fe0f}'
                && matches!(base, '0'..='9' | '#' | '*')
                && next == Some('\u{20e3}')
        }
        Some(base) => {
            !is_joiner(base)
                && !is_variation_selector(base)
                && (base >= '\u{530}' || matches!(base, '\u{a9}' | '\u{ae}'))
        }
    }
}

/// Everything with the Unicode property Default_Ignorable_Code_Point (Unicode 16, checked
/// against the tables of `regex-syntax` 0.8.11) is replaced, except:
///
/// - U+FE00 to U+FE0F, the variation selectors, which `sanitize` keeps where they have an
///   effect (see `selector_has_effect`);
/// - U+200C and U+200D, which `sanitize` keeps between two visible non-ASCII characters.
///
/// U+E0100 to U+E01EF, the second block of variation selectors, are replaced: no emoji
/// needs them.
fn is_unsafe(character: char) -> bool {
    // C0, DEL and C1. This covers ESC, BEL, newlines and the one-character CSI and OSC.
    character.is_control()
        || matches!(
            character,
            // Bidirectional marks, embeddings, overrides and isolates.
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            // Line and paragraph separators.
            | '\u{2028}' | '\u{2029}'
            // Invisible: soft hyphen, combining grapheme joiner, Hangul and Khmer fillers,
            // Mongolian free variation selectors and vowel separator, zero-width space,
            // word joiner and invisible operators, deprecated format characters, byte
            // order mark, specials and interlinear annotations, musical and shorthand
            // format controls, and tags with the second block of variation selectors.
            | '\u{00ad}' | '\u{034f}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}' | '\u{2060}'..='\u{2065}'
            | '\u{206a}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}'
        )
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use regex_syntax::hir::{Class, HirKind};

    use super::{REPLACEMENT, is_unsafe, sanitize};
    use crate::strategies::{config, text};

    /// What must not be in the result, from the Unicode tables of `regex-syntax`. The exceptions
    /// are what emoji and some scripts need: joiners and the first block of variation selectors.
    fn is_dangerous(character: char) -> bool {
        const CLASS: &str = concat!(
            r"[[\p{Cc}\p{Zl}\p{Zp}\p{Bidi_Control}\p{Default_Ignorable_Code_Point}]",
            r"--[\x{200c}\x{200d}\x{fe00}-\x{fe0f}]]",
        );
        thread_local! {
            static RANGES: Vec<(char, char)> = {
                let parsed = regex_syntax::parse(CLASS).expect("a class");
                let HirKind::Class(Class::Unicode(class)) = parsed.kind() else {
                    panic!("not a class of characters");
                };
                class.ranges().iter().map(|range| (range.start(), range.end())).collect()
            };
        }
        RANGES.with(|ranges| {
            ranges
                .iter()
                .any(|(first, last)| (*first..=*last).contains(&character))
        })
    }

    /// All of Unicode, between letters that would let a joiner or a selector stay.
    #[test]
    fn no_dangerous_character_is_left() {
        for character in '\0'..=char::MAX {
            let shown = sanitize(&format!("\u{2764}{character}\u{2764}"));
            if is_dangerous(character) {
                assert_eq!(
                    shown,
                    "\u{2764}\u{fffd}\u{2764}",
                    "U+{:04X}",
                    u32::from(character)
                );
            }
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn every_character_is_kept_or_replaced(value in text(24)) {
            let shown = sanitize(&value);

            prop_assert_eq!(shown.chars().count(), value.chars().count());
            for (old, new) in value.chars().zip(shown.chars()) {
                prop_assert!(new == old || new == REPLACEMENT, "{:?} {:?}", value, shown);
                prop_assert!(!is_dangerous(new), "{:?}", shown);
            }
            prop_assert_eq!(sanitize(&shown), shown);
        }
    }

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
    fn every_default_ignorable_character_is_replaced_except_the_kept_ones() {
        let ranges = [
            ('\u{ad}', '\u{ad}'),
            ('\u{34f}', '\u{34f}'),
            ('\u{61c}', '\u{61c}'),
            ('\u{115f}', '\u{1160}'),
            ('\u{17b4}', '\u{17b5}'),
            ('\u{180b}', '\u{180f}'),
            ('\u{200b}', '\u{200b}'),
            ('\u{200e}', '\u{200f}'),
            ('\u{202a}', '\u{202e}'),
            ('\u{2060}', '\u{206f}'),
            ('\u{3164}', '\u{3164}'),
            ('\u{feff}', '\u{feff}'),
            ('\u{ffa0}', '\u{ffa0}'),
            ('\u{fff0}', '\u{fffb}'),
            ('\u{1bca0}', '\u{1bca3}'),
            ('\u{1d173}', '\u{1d17a}'),
            ('\u{e0000}', '\u{e0fff}'),
        ];
        for (first, last) in ranges {
            for character in first..=last {
                assert_eq!(
                    sanitize(&format!("H{character}ome")),
                    "H�ome",
                    "U+{:04X}",
                    character as u32
                );
            }
        }
    }

    #[test]
    fn variation_selectors_only_stay_where_they_have_an_effect() {
        for selector in '\u{fe00}'..='\u{fe0f}' {
            let code = selector as u32;
            // Replaced: at the start, after ASCII, after letters of scripts without
            // variants (Latin with accents, Greek, Cyrillic), after a replaced character
            // or a joiner.
            for (before, shown_before, after) in [
                ("", "", "Home"),
                ("Home", "Home", ""),
                ("Ho", "Ho", "me"),
                ("Home ", "Home ", ""),
                ("Caf\u{e9}", "Caf\u{e9}", ""),
                ("Cafe\u{301}", "Cafe\u{301}", ""),
                ("\u{3b1}", "\u{3b1}", ""),
                ("\u{416}", "\u{416}", ""),
                ("a\u{1}", "a\u{fffd}", ""),
                ("\u{e9}\u{202e}", "\u{e9}\u{fffd}", ""),
                ("\u{e9}\u{200c}", "\u{e9}\u{200c}", ""),
            ] {
                let raw = format!("{before}{selector}{after}");
                let shown = sanitize(&raw);
                assert_ne!(shown, "Home", "U+{code:04X}");
                assert_eq!(
                    shown,
                    format!("{shown_before}\u{fffd}{after}"),
                    "U+{code:04X} {raw:?}"
                );
            }
            // Kept: after a visible non-ASCII character that can have variants, once.
            for base in ['\u{2615}', '\u{a9}', '\u{ae}', '\u{4e00}', '\u{2764}'] {
                let name = format!("{base}{selector}");
                assert_eq!(sanitize(&name), name, "U+{code:04X}");
                assert_eq!(
                    sanitize(&format!("{name}{selector}")),
                    format!("{name}\u{fffd}")
                );
            }
        }
    }

    #[test]
    fn keycaps_and_joined_emoji_keep_their_selectors() {
        for name in [
            "1\u{fe0f}\u{20e3}",
            "#\u{fe0f}\u{20e3}",
            "*\u{fe0f}\u{20e3}",
            "\u{2764}\u{fe0f}\u{200d}\u{1f525}",
            "\u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
            "\u{1f469}\u{200d}\u{2764}\u{fe0f}\u{200d}\u{1f48b}\u{200d}\u{1f468}",
            "\u{1f1f9}\u{1f1f7}",
        ] {
            assert_eq!(sanitize(name), name, "{name:?}");
        }
        // Without the keycap, the selector after a digit does nothing.
        assert_eq!(sanitize("1\u{fe0f}"), "1\u{fffd}");
        assert_eq!(sanitize("a\u{fe0f}\u{20e3}"), "a\u{fffd}\u{20e3}");
        assert_eq!(sanitize("1\u{fe0e}\u{20e3}"), "1\u{fffd}\u{20e3}");
    }

    #[test]
    fn joiners_between_letters_are_kept() {
        assert_eq!(sanitize("é\u{200d}é\u{200c}é"), "é\u{200d}é\u{200c}é");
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
            // The same in decomposed form: leading consonants, vowels, trailing consonants.
            "\u{110b}\u{1161}\u{1101}\u{1175}\u{11a8}\u{110f}\u{1165}\u{1111}\u{1175}",
            "\u{1109}\u{116d}\u{11bc}\u{1100}\u{1161}\u{11ab}\u{1112}\u{1161}\u{11b7}",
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
            "Home\u{fe0f}\u{fe0f}",
            "\u{2764}\u{fe0f}\u{200d}\u{1f525}\u{fe0f}\u{fe0f}",
            "\u{e9}\u{fe0f}\u{200d}\u{fe0f}\u{e9}",
            "1\u{fe0f}\u{20e3}\u{fe0f}",
        ] {
            let once = sanitize(raw);
            assert!(!once.contains(is_unsafe), "{raw:?}");
            assert_eq!(once.chars().count(), raw.chars().count(), "{raw:?}");
            assert_eq!(sanitize(&once), once, "{raw:?}");
        }
    }
}
