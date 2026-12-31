//! Making up passwords.

use zeroize::Zeroizing;

use crate::crypto;
use crate::secret::SecretString;

/// Nobody can guess one of these, and hardly a website wants shorter ones.
pub const SHORTEST: usize = 12;
/// Hardly a website forbids one of these.
pub const FOR_WEBSITES: &[u8] = b"-_.:!";
/// The letters and digits without those that look like others.
const LETTERS: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Every character is as likely as every other one. Has at least one lower case letter, one upper case
/// letter, one digit and one of the symbols, if there are any, because many websites want that.
/// Needs a `length` that has room for these.
pub fn random(length: usize, symbols: &[u8]) -> SecretString {
    let from = [LETTERS, symbols].concat();
    let kinds: [fn(&u8) -> bool; 4] = [
        u8::is_ascii_lowercase,
        u8::is_ascii_uppercase,
        u8::is_ascii_digit,
        u8::is_ascii_punctuation,
    ];
    let kinds = &kinds[..if symbols.is_empty() { 3 } else { 4 }];
    let mut byte = Zeroizing::new([0]);
    loop {
        let mut password = Zeroizing::new(String::with_capacity(length));
        while password.len() < length {
            crypto::random(&mut *byte);
            let number = usize::from(byte[0]);
            // Bytes above the last multiple would make the first characters more likely.
            if number < 256 / from.len() * from.len() {
                password.push(char::from(from[number % from.len()]));
            }
        }
        // A new one, as a changed one would be easier to guess.
        if kinds
            .iter()
            .all(|is_it| password.as_bytes().iter().any(is_it))
        {
            return SecretString::from(password.as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn have_what_websites_want() {
        for (length, symbols) in [(12, FOR_WEBSITES), (20, FOR_WEBSITES), (64, b"")] {
            for _ in 0..50 {
                let password = random(length, symbols);
                let password = password.reveal();
                assert_eq!(password.len(), length);
                assert!(!password.contains(['l', 'I', 'O', '0', '1']));
                assert!(password.contains(|it: char| it.is_ascii_lowercase()));
                assert!(password.contains(|it: char| it.is_ascii_uppercase()));
                assert!(password.contains(|it: char| it.is_ascii_digit()));
                let is_symbol = |it: &u8| !it.is_ascii_alphanumeric();
                let found: Vec<_> = password.bytes().filter(is_symbol).collect();
                assert_eq!(found.is_empty(), symbols.is_empty());
                assert!(found.iter().all(|it| symbols.contains(it)));
            }
        }
    }

    /// So long that each kind is always there, and nothing is drawn again.
    #[test]
    fn no_character_comes_more_often() {
        const EACH: usize = 10_000;
        let characters = LETTERS.len() + FOR_WEBSITES.len();
        let password = random(EACH * characters, FOR_WEBSITES);
        let mut counts: HashMap<u8, usize> = HashMap::new();
        for byte in password.reveal().bytes() {
            *counts.entry(byte).or_default() += 1;
        }
        assert_eq!(counts.len(), characters);
        // Chance alone gets that far less than once in 10^20 times. Without leaving out the last bytes,
        // some would come a fifth more often.
        assert!(counts.values().all(|it| it.abs_diff(EACH) < EACH / 10));
    }
}
