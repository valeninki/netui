//! Text that must not stay in memory.

use std::fmt;

use zeroize::Zeroizing;

/// More than the 63 bytes that a WPA passphrase can have, so that typing one never has to move it.
const TYPING_CAPACITY: usize = 64;

/// A passphrase. Its memory is overwritten when it is dropped.
///
/// There is no `Clone`, so that every copy is made on purpose, and `Debug` does not show the text.
/// Moving a secret copies only the pointer to the text.
#[derive(Default, PartialEq, Eq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    /// An empty one to type into.
    pub fn for_typing() -> Self {
        Self::with_capacity(TYPING_CAPACITY)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self(Zeroizing::new(String::with_capacity(capacity)))
    }

    pub fn push(&mut self, character: char) {
        let needed = self.0.len() + character.len_utf8();
        if needed > self.0.capacity() {
            // `String` would free the old text without overwriting it.
            let mut larger = Self::with_capacity(needed.max(2 * self.0.capacity()));
            larger.0.push_str(&self.0);
            *self = larger;
        }
        self.0.push(character);
    }

    /// The character stays in memory until the next one replaces it or the secret is dropped.
    pub fn pop(&mut self) {
        self.0.pop();
    }

    /// The text itself. Do not keep a copy of it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret(..)")
    }
}

#[cfg(test)]
impl From<&str> for Secret {
    fn from(text: &str) -> Self {
        Self(Zeroizing::new(text.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::Secret;

    #[test]
    fn a_passphrase_of_any_valid_length_is_typed_without_moving_it() {
        let mut secret = Secret::for_typing();
        let start = secret.expose().as_ptr();

        for _ in 0..63 {
            secret.push('x');
        }

        assert_eq!(secret.expose().as_ptr(), start);
        assert_eq!(secret.expose(), "x".repeat(63));
    }

    /// iwd refuses it, but the field has no limit of its own.
    #[test]
    fn longer_text_is_kept_in_full() {
        let text: String = ('a'..='z')
            .chain("äß€😀".chars())
            .cycle()
            .take(300)
            .collect();
        for mut secret in [Secret::default(), Secret::for_typing()] {
            for character in text.chars() {
                secret.push(character);
            }
            assert_eq!(secret.expose(), text);

            secret.pop();
            assert_eq!(secret.expose().chars().count(), 299);
        }
    }

    #[test]
    fn debug_output_tells_neither_the_text_nor_its_length() {
        assert_eq!(format!("{:?}", Secret::from("hunter2")), "Secret(..)");
        assert_eq!(format!("{:?}", Secret::default()), "Secret(..)");
    }
}
