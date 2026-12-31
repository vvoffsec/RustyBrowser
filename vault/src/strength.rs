//! Whether a master password is good enough, and suggestions for one.
//!
//! No rule can tell how good a password is, as it can't know what others know about the person. So
//! this only refuses what programs that guess passwords try first.

use zeroize::Zeroizing;

use crate::crypto::normalized;
use crate::recovery::{LONGEST_WORD, TransferCode};
use crate::secret::SecretString;

const WORDS: usize = 6;

const FEWEST_CHARACTERS: usize = 12;
const FEWEST_DIFFERENT: usize = 6;
/// Enough to see what kind of password it is, and a pasted book doesn't take forever.
const MOST_CHARACTERS: usize = 200;

/// Characters next to each other here are easy to guess, in both directions.
const ROWS: [&str; 14] = [
    "abcdefghijklmnopqrstuvwxyz",
    "01234567890",
    "qwertyuiop",
    "qwertzuiop",
    "azertyuiop",
    "asdfghjkl",
    "qsdfghjklm",
    "zxcvbnm",
    "yxcvbnm",
    "1q2w3e4r5t6y7u8i9o0p",
    "q1w2e3r4t5y6u7i8o9p0",
    "1a2s3d4f5g6h7j8k9l",
    "a1s2d3f4g5h6j7k8l9",
    "1qaz2wsx3edc4rfv5tgb6yhn7ujm8ik9ol0p",
];

/// The signs on the keys from 1 to 0 of an American keyboard.
const SIGNS: &str = "!@#$%^&*()";

/// The most common passwords that aren't in a row above, without digits at the end.
const COMMON: [&str; 46] = [
    "password",
    "passwort",
    "contraseña",
    "motdepasse",
    "letmein",
    "iloveyou",
    "welcome",
    "admin",
    "administrator",
    "master",
    "login",
    "secret",
    "changeme",
    "trustno",
    "access",
    "dragon",
    "monkey",
    "sunshine",
    "princess",
    "shadow",
    "football",
    "baseball",
    "superman",
    "batman",
    "starwars",
    "pokemon",
    "michael",
    "jennifer",
    "charlie",
    "whatever",
    "freedom",
    "computer",
    "internet",
    "samsung",
    "google",
    "facebook",
    "hello",
    "qwerty",
    "qwertz",
    "azerty",
    "rustybrowser",
    "correcthorsebatterystaple",
    "tobeornottobe",
    "maytheforcebewithyou",
    "thequickbrownfox",
    "openthedoor",
];

/// Six random words. Each is one of 2048 and is worth 11 bits, so this has 66 bits.
///
/// Argon2id with 256 MiB makes every guess fill that much memory at least three times. A graphics
/// card manages perhaps a few hundred in a second. Ten thousand of them would still need hundreds of
/// thousands of years on average, and only after they have the device secret as well.
pub fn suggest() -> SecretString {
    // The first words of a new code. They have 11 random bits each, so there is no bias, and its
    // checksum is only in the last one.
    let words = TransferCode::generate().words();
    // Never grows, which would leave a copy behind.
    let mut text = String::with_capacity(WORDS * (LONGEST_WORD + 1));
    for word in words.reveal().split(' ').take(WORDS) {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(word);
    }
    SecretString::new(text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strength {
    /// Why, for the person.
    Weak(&'static str),
    /// Nothing is wrong with it that a simple rule can find.
    Good,
}

pub fn judge(password: &SecretString) -> Strength {
    // As it will be used. Wide letters, for example, are the same as the usual ones.
    let password = normalized(password);
    let text = || password.reveal().chars().take(MOST_CHARACTERS);
    let all = lowercase(text(), |_| true);
    // What people put between things, without making them harder to guess.
    let solid = lowercase(text(), |it| !" -_.,/".contains(it));

    if all.len() < FEWEST_CHARACTERS {
        return Strength::Weak("This is too short. Use at least 12 characters.");
    }
    let mut different = Zeroizing::new(all.to_vec());
    different.sort_unstable();
    different.dedup();
    if different.len() < FEWEST_DIFFERENT {
        return Strength::Weak("This has too few different characters.");
    }
    if all.len() < 20 && !all.iter().any(|it| it.is_alphabetic()) {
        return Strength::Weak("This is only numbers and signs, such as a date. Add some words.");
    }
    if is_common(&solid) {
        return Strength::Weak(
            "Apart from numbers and signs, this is little more than one of the most common \
             passwords.",
        );
    }
    // How often something new starts.
    let new = (solid.windows(2)).filter(|pair| !matches!(pair, [a, b] if are_neighbours(*a, *b)));
    if new.count() < FEWEST_DIFFERENT {
        return Strength::Weak(
            "Much of this follows the keyboard, the alphabet or the numbers, which is easy to guess.",
        );
    }
    let repeats = |size| {
        solid
            .iter()
            .skip(size)
            .eq(solid.iter().take(solid.len() - size))
    };
    if (1..=solid.len() / 2).any(repeats) {
        return Strength::Weak(
            "This is the same part several times. Say it only once, and add more.",
        );
    }
    if is_a_few_words(text()) {
        return Strength::Weak(
            "This has fewer than four words, and only numbers or signs besides. Use at least four \
             that don't belong together.",
        );
    }
    Strength::Good
}

/// Never grows, which would leave a copy behind.
fn lowercase(
    text: impl Iterator<Item = char>,
    is_wanted: impl Fn(char) -> bool,
) -> Zeroizing<Vec<char>> {
    let mut found = Zeroizing::new(Vec::with_capacity(MOST_CHARACTERS));
    let wanted = text.filter(|it| is_wanted(*it));
    found.extend(wanted.filter_map(|it| it.to_lowercase().next()));
    found
}

fn are_neighbours(one: char, other: char) -> bool {
    let key = |letter| match SIGNS.find(letter) {
        Some(9) => '0',
        Some(place) => char::from(b'1' + place as u8),
        None => letter,
    };
    let (one, other) = (key(one), key(other));
    one == other
        || ROWS.iter().any(|row| {
            (row.chars().zip(row.chars().skip(1)))
                .any(|pair| pair == (one, other) || pair == (other, one))
        })
}

/// Whether hardly any letters are left without the common passwords in it.
fn is_common(text: &[char]) -> bool {
    let mut rest = text;
    let (mut found, mut others) = (false, 0);
    while let [first, after @ ..] = rest {
        let size = (COMMON.iter())
            .filter(|common| starts_like(rest, common))
            .map(|common| common.chars().count())
            .max();
        if let Some(size) = size {
            found = true;
            rest = rest.get(size..).unwrap_or_default();
        } else {
            others += usize::from(first.is_alphabetic());
            rest = after;
        }
    }
    found && others < FEWEST_DIFFERENT
}

/// Also if some letters are written as signs that look like them.
fn starts_like(text: &[char], word: &str) -> bool {
    let mut text = text.iter();
    word.chars().all(|letter| {
        text.next().is_some_and(|sign| {
            *sign == letter
                || matches!(
                    (*sign, letter),
                    ('4' | '@', 'a')
                        | ('3', 'e')
                        | ('1' | '!' | '|', 'i' | 'l')
                        | ('0', 'o')
                        | ('5' | '$', 's')
                        | ('7' | '+', 't')
                )
        })
    })
}

/// Fewer than four words, such as a name, with any numbers and signs around them. A capital can
/// start a word too, as in `JohnSmith`. Random letters are rarely taken for words if they have
/// capitals or numbers in the middle.
fn is_a_few_words(text: impl Iterator<Item = char>) -> bool {
    let (mut words, mut letters) = (0, 0);
    // The word so far, what was in front of it, and the last sign.
    let (mut size, mut before, mut last) = (0, ' ', ' ');
    for sign in text.chain([' ']) {
        let is_next_word = last.is_lowercase() && sign.is_uppercase();
        if size > 0 && (is_next_word || !sign.is_alphabetic()) {
            // Two capitals can end a name, such as that of a club.
            let least = if before.is_alphabetic() { 2 } else { 3 };
            if size < least && (before.is_numeric() || sign.is_alphanumeric()) {
                return false;
            }
            words += 1;
            size = 0;
        }
        if sign.is_alphabetic() {
            if size == 0 {
                before = last;
            } else if size > 1 && sign.is_uppercase() != last.is_uppercase() {
                return false;
            }
            size += 1;
            // Chinese, Japanese and Korean say much more with each sign.
            letters += if sign >= '\u{2e80}' { 3 } else { 1 };
        }
        last = sign;
    }
    (1..4).contains(&words) && letters < 20
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn reason(password: &str) -> &'static str {
        match judge(&password.into()) {
            Strength::Weak(reason) => reason,
            Strength::Good => panic!("{password} is good"),
        }
    }

    #[test]
    fn suggestions_are_good() {
        let known: Vec<&str> = include_str!("words.txt").lines().collect();
        assert_eq!(known.len(), 1 << 11);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let text = suggest();
            let words: Vec<&str> = text.reveal().split(' ').collect();
            assert_eq!(words.len(), 6);
            assert!(words.iter().all(|word| known.contains(word)));
            assert_eq!(judge(&text), Strength::Good);
            seen.extend(words.into_iter().map(str::to_owned));
        }
        // 6000 words of 2048 leave out about 110, wherever they are in the list.
        assert!(seen.len() > 1800);
        for half in known.chunks(1024) {
            assert!(half.iter().filter(|word| seen.contains(**word)).count() > 850);
        }
    }

    #[test]
    fn says_why_a_password_is_weak() {
        for (start, passwords) in [
            ("This is too short", &["", "x", "kT9#vQ2!mZ7"][..]),
            (
                "This has too few",
                &["aaaaaaaaaaaa", "ababab ABABAB 111", "      ......      "],
            ),
            (
                "Much of this follows",
                &[
                    "1q2w3e4r5t6y",
                    "1qaz2wsx3edc",
                    "a-b-c-d-e-f-g-h",
                    "abcdefghijkl",
                    "asdfghjkl;123",
                    "poiuytrewq098",
                    "liverpool1234",
                    "q1w2e3r4t5y6u7i8o9p0",
                    "1a2s3d4f5g6h",
                    "!QAZ@WSX#EDC$RFV",
                    "!@#$%^&*()_x",
                ],
            ),
            (
                "This is the same part",
                &["hunter2hunter2", "Rumpel Rumpel Rumpel", "xk39fmxk39fmxk3"],
            ),
            (
                "Apart from numbers and signs",
                &[
                    "Password2024!",
                    "password1234",
                    "QWERTZUIOP12345",
                    "P@ssw0rd!!2023",
                    "my password 1234",
                    "I love you 2016!",
                    "Correct Horse Battery Staple",
                    "admin-login-secret",
                    "ｐａｓｓｗｏｒｄ１２３４",
                    "hello 8302749102847561",
                ],
            ),
            (
                "This is only numbers",
                &[
                    "31.12.1999 - 24",
                    "0176 5550 1943",
                    "123456789012",
                    "- _ . , / - _ . , /",
                ],
            ),
            (
                "This has fewer than four words",
                &[
                    "christopher1985",
                    "Thomas Müller 1985",
                    "2019 Alexandra!!",
                    "correct horse",
                    "my dog Rex 2019",
                    "JOHNATHAN-1977",
                    "JohnSmith1985",
                    "PasswordManager1",
                    "LiverpoolFC2023",
                    "mvkwqhzrtyxbnpda",
                ],
            ),
        ] {
            for password in passwords {
                assert!(
                    reason(password).starts_with(start),
                    "{password}: {}",
                    reason(password)
                );
            }
        }
    }

    #[test]
    fn leaves_good_passwords_alone() {
        for password in [
            "violin dust harbor nine",
            "violindustharborninepepper",
            "kT9#vQ2!mZ7x",
            "kq83hs72hd91",
            "kTqZmXwPrLdB",
            "8493 0276 1158 3920 47",
            "the password of my old bicycle",
            "蓝色大象在月亮上吃午饭吧",
        ] {
            assert_eq!(judge(&password.into()), Strength::Good, "{password}");
        }
    }

    #[test]
    fn a_very_long_text_is_quick() {
        let start = std::time::Instant::now();
        let mut text = "a1".repeat(1_000_000);
        text.push('x');
        assert!(matches!(judge(&text.as_str().into()), Strength::Weak(_)));
        // It would take hours if each letter were compared with each other one.
        assert!(start.elapsed().as_secs() < 60);
    }

    proptest! {
        #[test]
        fn any_text_is_handled(text: String) {
            judge(&text.as_str().into());
        }
    }
}
