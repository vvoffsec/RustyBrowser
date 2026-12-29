//! Codes made of words, to be printed or typed: the recovery code that opens backups, and the
//! one-time code for moving to another computer.
//!
//! They follow BIP39, the common standard for this. Only its word list comes from the `bip39`
//! crate, because that crate's own type for codes leaves copies in memory.

use std::fmt;

use bip39::Language;

use crate::harden::SecretMemory;
use crate::secret::{Key, SecretString};
use crate::{Error, Result, crypto};

const BITS_PER_WORD: usize = 11;
const LONGEST_WORD: usize = 8;

macro_rules! not_on_the_list {
    ($($number:literal)*) => {
        [$(concat!("word ", $number, " isn't on the word list")),*]
    };
}
const NOT_ON_THE_LIST: [&str; 24] =
    not_on_the_list!(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24);

/// 24 words that open the backups. The vault never stores them.
pub type RecoveryCode = WordCode<32>;

/// 12 words that open one transfer to another computer.
pub type TransferCode = WordCode<16>;

/// `BYTES` random bytes, shown as words. The byte after them holds the checksum.
pub struct WordCode<const BYTES: usize>(SecretMemory);

impl<const BYTES: usize> WordCode<BYTES> {
    const COUNT: usize = BYTES * 3 / 4;
    const WRONG_COUNT: &str = if Self::COUNT == 24 {
        "the code should have 24 words"
    } else {
        "the code should have 12 words"
    };

    pub fn generate() -> Self {
        let mut code = Self(SecretMemory::new(BYTES + 1));
        crypto::random(&mut code.0[..BYTES]);
        code.0[BYTES] = code.checksum();
        code
    }

    /// Reads what a person typed or pasted. Forgives capitals, spaces, line breaks and numbering.
    pub fn parse(text: &str) -> Result<Self> {
        if split(text).count() != Self::COUNT {
            return Err(Error::Refused(Self::WRONG_COUNT));
        }
        let mut code = Self(SecretMemory::new(BYTES + 1));
        for (place, (word, problem)) in split(text).zip(NOT_ON_THE_LIST).enumerate() {
            let index = Language::English
                .word_list()
                .iter()
                .position(|known| known.eq_ignore_ascii_case(word))
                .ok_or(Error::Refused(problem))?;
            code.set_word(place, index);
        }
        if code.0[BYTES] != code.checksum() {
            return Err(Error::Refused(
                "all words are on the list, but one is wrong or in the wrong place",
            ));
        }
        Ok(code)
    }

    /// All words in order, with a space between them.
    pub fn words(&self) -> SecretString {
        // Never grows, which would leave a copy behind.
        let mut words = String::with_capacity(Self::COUNT * (LONGEST_WORD + 1));
        for place in 0..Self::COUNT {
            if place > 0 {
                words.push(' ');
            }
            words.push_str(self.word(place));
        }
        SecretString::new(words)
    }

    /// Whether `word` is the one at `position`, which counts from 1 as on the printed page.
    pub fn confirms(&self, position: usize, word: &str) -> bool {
        let mut typed = split(word);
        match (position.checked_sub(1), typed.next(), typed.next()) {
            (Some(place), Some(word), None) if place < Self::COUNT => {
                self.word(place).eq_ignore_ascii_case(word)
            }
            _ => false,
        }
    }

    fn word(&self, place: usize) -> &'static str {
        let index = (0..BITS_PER_WORD).fold(0, |index, bit| {
            let bit = place * BITS_PER_WORD + bit;
            index << 1 | usize::from(self.0[bit / 8] >> (7 - bit % 8) & 1)
        });
        Language::English.word_list()[index]
    }

    fn set_word(&mut self, place: usize, index: usize) {
        for bit in 0..BITS_PER_WORD {
            let value = (index >> (BITS_PER_WORD - 1 - bit) & 1) as u8;
            let bit = place * BITS_PER_WORD + bit;
            self.0[bit / 8] |= value << (7 - bit % 8);
        }
    }

    /// One bit for every four bytes. The rest of the byte is zero.
    fn checksum(&self) -> u8 {
        let unused_bits = 8 - BYTES / 4;
        crypto::sha256(&self.0[..BYTES])[0] >> unused_bits << unused_bits
    }

    /// The random bytes as a key, with zeros after them if they are fewer.
    fn as_key(&self) -> Key {
        Key::fill(|own| own[..BYTES].copy_from_slice(&self.0[..BYTES]))
    }
}

impl RecoveryCode {
    /// The key for all backups made with this code. The vault keeps it, to make new ones.
    pub fn backup_key(&self) -> Key {
        self.as_key().derive("recovery code: backups")
    }
}

impl TransferCode {
    /// The key for one transfer. `salt` is random and new each time, and isn't secret.
    pub fn key(&self, salt: &[u8]) -> Key {
        self.as_key().combine(salt, "transfer code")
    }
}

impl<const BYTES: usize> fmt::Debug for WordCode<BYTES> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WordCode(..)")
    }
}

/// The words in a text, without numbers and punctuation.
fn split(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !character.is_alphabetic())
        .filter(|word| !word.is_empty())
}

#[cfg(test)]
mod tests {
    use bip39::Mnemonic;
    use proptest::prelude::*;

    use super::*;

    fn problem<const BYTES: usize>(text: &str) -> String {
        WordCode::<BYTES>::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn the_word_list_is_the_standard_one() {
        let list = Language::English.word_list();
        assert_eq!(list.len(), 2048);
        assert!(list.is_sorted());
        assert!(list.iter().all(|word| {
            (3..=LONGEST_WORD).contains(&word.len())
                && word.bytes().all(|byte| byte.is_ascii_lowercase())
        }));
        // The first four letters are enough to tell all words apart.
        let mut starts: Vec<_> = list
            .iter()
            .map(|word| word.get(..4).unwrap_or(word))
            .collect();
        starts.dedup();
        assert_eq!(starts.len(), 2048);
        assert_eq!(
            (list[0], list[1023], list[2047]),
            ("abandon", "lend", "zoo")
        );
    }

    fn round_trip<const BYTES: usize>() {
        for _ in 0..200 {
            let code = WordCode::<BYTES>::generate();
            let words = code.words();
            assert_eq!(words.reveal().split(' ').count(), BYTES * 3 / 4);
            // The bip39 crate has to agree, so that other tools could read a code too.
            let standard = Mnemonic::from_entropy(&code.0[..BYTES]).unwrap();
            assert!(standard.words().eq(words.reveal().split(' ')));
            let parsed = WordCode::<BYTES>::parse(words.reveal()).unwrap();
            assert_eq!(parsed.0[..], code.0[..]);
        }
    }

    #[test]
    fn codes_round_trip() {
        round_trip::<32>();
        round_trip::<16>();
        assert_ne!(
            RecoveryCode::generate().words(),
            RecoveryCode::generate().words()
        );
    }

    #[test]
    fn typing_is_forgiven() {
        let code = RecoveryCode::generate();
        let words = code.words();
        let numbered = |separator: &str, end: &str| -> String {
            let words = words.reveal().split(' ').enumerate();
            words
                .map(|(place, word)| format!("{}{separator}{word}{end}", place + 1))
                .collect()
        };
        for text in [
            words.reveal().to_uppercase(),
            words.reveal().replace(' ', " \r\n\t  "),
            format!("\u{feff}  {}\n", words.reveal().replace(' ', "\u{a0}")),
            numbered(". ", "\n"),
            numbered(".", "  "),
            numbered(") ", ", "),
        ] {
            let parsed = RecoveryCode::parse(&text).unwrap();
            assert_eq!(parsed.backup_key(), code.backup_key());
        }
    }

    #[test]
    fn mistakes_are_explained_without_the_words() {
        let all_zeros = format!("{}art", "abandon ".repeat(23));
        assert!(RecoveryCode::parse(&all_zeros).is_ok());
        assert_eq!(
            problem::<32>(&all_zeros.replace("art", "zoo")),
            "refused: all words are on the list, but one is wrong or in the wrong place"
        );
        assert_eq!(
            problem::<32>(&all_zeros.replacen("abandon abandon", "abandon hunter", 1)),
            "refused: word 2 isn't on the word list"
        );
        assert_eq!(
            problem::<32>(&all_zeros.replace("art", "ärt")),
            "refused: word 24 isn't on the word list"
        );
        for text in ["", "abandon", &format!("{all_zeros} art")] {
            assert_eq!(
                problem::<32>(text),
                "refused: the code should have 24 words"
            );
        }
        // One kind of code isn't taken for the other.
        assert_eq!(
            problem::<16>(&all_zeros),
            "refused: the code should have 12 words"
        );
        assert!(TransferCode::parse(&format!("{}about", "abandon ".repeat(11))).is_ok());
    }

    #[test]
    fn confirms_only_the_right_word() {
        let code = RecoveryCode::parse(&format!("{}art", "abandon ".repeat(23))).unwrap();
        assert!(code.confirms(1, "abandon"));
        assert!(code.confirms(24, " 24. Art\n"));
        for (position, word) in [
            (0, "abandon"),
            (1, "art"),
            (1, ""),
            (1, "aband"),
            (1, "abandon art"),
            (24, "abandon"),
            (25, "art"),
            (usize::MAX, "art"),
        ] {
            assert!(!code.confirms(position, word));
        }
    }

    #[test]
    fn keys_depend_on_the_code_and_salt() {
        let recovery = RecoveryCode::generate();
        assert_eq!(recovery.backup_key(), recovery.backup_key());
        assert_ne!(recovery.backup_key(), recovery.as_key());
        assert_ne!(recovery.backup_key(), RecoveryCode::generate().backup_key());

        let transfer = TransferCode::generate();
        assert_eq!(transfer.key(b"a"), transfer.key(b"a"));
        assert_ne!(transfer.key(b"a"), transfer.key(b"b"));
        assert_ne!(transfer.key(b"a"), TransferCode::generate().key(b"a"));
    }

    #[test]
    fn nothing_is_printed() {
        assert_eq!(format!("{:?}", RecoveryCode::generate()), "WordCode(..)");
    }

    proptest! {
        #[test]
        fn any_text_is_handled(text in any::<String>(), indexes in prop::collection::vec(0..2048_usize, 24)) {
            let _ = RecoveryCode::parse(&text);
            let _ = RecoveryCode::generate().confirms(1, &text);
            let list = Language::English.word_list();
            let words: Vec<_> = indexes.iter().map(|index| list[*index]).collect();
            let words = words.join(" ");
            let standard = Mnemonic::parse_in_normalized(Language::English, &words);
            prop_assert_eq!(RecoveryCode::parse(&words).is_ok(), standard.is_ok());
        }
    }
}
