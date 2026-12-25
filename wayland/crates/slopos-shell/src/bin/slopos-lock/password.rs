//! The password the person is typing into the lock. It lives in a buffer that
//! is zeroed when it is cleared or dropped, and it has a length cap so a held
//! key cannot grow it without limit.
//!

use zeroize::Zeroizing;

/// Longest password the lock accepts, in characters.
pub const MAX_PASSWORD_CHARS: usize = 512;

/// Bytes reserved up front. Every character is at most four UTF-8 bytes, so
/// the buffer never reallocates (a reallocation would leave an unzeroed copy).
const RESERVED_BYTES: usize = MAX_PASSWORD_CHARS * 4;

pub struct Password(Zeroizing<String>);

impl Default for Password {
    fn default() -> Self {
        Self::new()
    }
}

impl Password {
    pub fn new() -> Self {
        Self(Zeroizing::new(String::with_capacity(RESERVED_BYTES)))
    }

    /// The typed text. Used only to hand the password to the PAM check.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Number of characters typed (what the prompt draws as stars).
    pub fn chars(&self) -> usize {
        self.0.chars().count()
    }

    /// Add one character. `false` when the cap would be exceeded.
    pub fn push(&mut self, ch: char) -> bool {
        if self.chars() >= MAX_PASSWORD_CHARS {
            return false;
        }
        self.0.push(ch);
        true
    }

    /// Add text. Refused as a whole when it would exceed the cap.
    pub fn push_str(&mut self, text: &str) -> bool {
        if self.chars() + text.chars().count() > MAX_PASSWORD_CHARS {
            return false;
        }
        self.0.push_str(text);
        true
    }

    /// Remove the last character. The removed bytes stay in the reserved
    /// buffer until [`Self::clear`] or drop zeroes all of it.
    pub fn pop(&mut self) {
        self.0.pop();
    }

    /// Forget everything typed, zeroing the buffer.
    pub fn clear(&mut self) {
        // Overwrites the whole allocation, not just the typed bytes, then empties it.
        zeroize::Zeroize::zeroize(&mut *self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_text_is_kept_in_order() {
        let mut password = Password::new();
        assert!(password.push('a'));
        assert!(password.push_str("bc"));
        assert_eq!(password.as_str(), "abc");
        assert_eq!(password.chars(), 3);
    }

    #[test]
    fn a_password_may_reach_the_cap_but_not_pass_it() {
        let mut password = Password::new();
        for _ in 0..MAX_PASSWORD_CHARS {
            assert!(password.push('x'));
        }
        assert_eq!(password.chars(), MAX_PASSWORD_CHARS);
        assert!(!password.push('x'), "the 513th character is refused");
        assert_eq!(password.chars(), MAX_PASSWORD_CHARS);
    }

    #[test]
    fn a_pasted_text_that_would_pass_the_cap_is_refused_whole() {
        let mut password = Password::new();
        for _ in 0..(MAX_PASSWORD_CHARS - 2) {
            assert!(password.push('x'));
        }
        assert!(!password.push_str("abc"));
        assert_eq!(password.chars(), MAX_PASSWORD_CHARS - 2);
        assert!(password.push_str("ab"));
        assert_eq!(password.chars(), MAX_PASSWORD_CHARS);
    }

    #[test]
    fn the_cap_counts_characters_not_bytes() {
        let mut password = Password::new();
        for _ in 0..MAX_PASSWORD_CHARS {
            assert!(password.push('é'));
        }
        assert_eq!(password.chars(), MAX_PASSWORD_CHARS);
        assert!(!password.push('é'));
    }

    #[test]
    fn backspace_removes_one_character_and_clear_empties_it() {
        let mut password = Password::new();
        assert!(password.push_str("pw1"));
        password.pop();
        assert_eq!(password.as_str(), "pw");
        password.clear();
        assert_eq!(password.as_str(), "");
        assert_eq!(password.chars(), 0);
    }
}
