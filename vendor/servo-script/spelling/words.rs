/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which parts of a text are words that can be looked up. `tests/spelling.rs` tests it.

use std::ops::Range;

/// Whether an English dictionary knows something about it. Others, such as Greek, are never wrong.
fn is_latin(letter: char) -> bool {
    letter.is_alphabetic() && letter < '\u{250}'
}

fn is_apostrophe(letter: char) -> bool {
    matches!(letter, '\'' | '’')
}

/// The words of a text, without names such as `RustyBrowser` or `NASA`, addresses, and words with
/// numbers.
pub(super) fn words_in(text: &[char]) -> Vec<Range<usize>> {
    let mut words = Vec::new();
    let mut at = 0;
    for piece in text.split(|letter| letter.is_whitespace()) {
        let start = at;
        at += piece.len() + 1;
        let is_technical = |letter: &char| letter.is_numeric() || "@/\\_#".contains(*letter);
        let is_address = |three: &[char]| {
            three[0].is_alphabetic() && three[1] == '.' && three[2].is_alphabetic()
        };
        if piece.iter().any(is_technical) || piece.windows(3).any(is_address) {
            continue;
        }
        // Accents can also come as letters of their own, which the dictionary doesn't know.
        let is_accent = |letter: char| ('\u{300}'..='\u{36f}').contains(&letter);
        let is_in_word =
            |letter: char| letter.is_alphabetic() || is_apostrophe(letter) || is_accent(letter);
        let mut from = 0;
        for word in piece.chunk_by(|a, b| is_in_word(*a) == is_in_word(*b)) {
            let first = word.iter().position(|letter| !is_apostrophe(*letter));
            let last = word.iter().rposition(|letter| !is_apostrophe(*letter));
            if let (Some(first), Some(last)) = (first, last) {
                let range = start + from + first..start + from + last + 1;
                let word = &word[first..=last];
                let is_known = |letter: &char| is_latin(*letter) || is_apostrophe(*letter);
                if word.len() > 1
                    && word.iter().all(is_known)
                    && !word[1..].iter().any(|letter| letter.is_uppercase())
                {
                    words.push(range);
                }
            }
            from += word.len();
        }
    }
    words
}

/// How many letters are shown of what is before this place, which is counted in UTF-16. Nothing if the
/// last of them isn't shown, such as a space at the end of a line.
pub(super) fn shown_before(
    written: &str,
    shown: impl Iterator<Item = char>,
    at: usize,
) -> Option<usize> {
    let mut shown = shown.peekable();
    let (mut place, mut count, mut is_shown) = (0, 0, true);
    for letter in written.chars() {
        if place >= at {
            break;
        }
        place += letter.len_utf16();
        // A style can make other letters of them, such as capital ones.
        is_shown = (shown.next_if(|it| it.is_whitespace() == letter.is_whitespace())).is_some();
        count += usize::from(is_shown);
    }
    is_shown.then_some(count)
}

/// Where a letter of the shown text is in the written one, which can have more white space. Counted
/// in UTF-16, as scripts do. Nothing if the page shows other letters than were written.
pub(super) fn written_place(written: &str, shown: &str, at: usize) -> Option<u32> {
    let mut written = written.chars();
    let mut place = 0;
    let mut shown = shown.chars();
    for number in 0..=at {
        let Some(wanted) = shown.next() else {
            // The end of the text.
            return (number == at).then_some(place);
        };
        loop {
            let letter = written.next()?;
            let is_it = letter == wanted || (letter.is_whitespace() && wanted.is_whitespace());
            if is_it && number == at {
                return Some(place);
            }
            place += letter.len_utf16() as u32;
            if is_it {
                break;
            }
            if !letter.is_whitespace() {
                return None;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caret_is_found_in_what_is_shown() {
        for (written, shown, at, before) in [
            ("teh cat", "teh cat", 3, Some(3)),
            ("\n  teh  cat", "teh cat", 6, Some(3)),
            ("teh ", "teh", 4, None),
            ("😀 teh", "😀 teh", 6, Some(5)),
            ("teh", "Teh", 3, Some(3)),
            ("", "", 0, Some(0)),
        ] {
            assert_eq!(
                shown_before(written, shown.chars(), at),
                before,
                "{written:?}"
            );
        }
    }

    fn words(text: &str) -> Vec<String> {
        let text: Vec<char> = text.chars().collect();
        let words = words_in(&text).into_iter();
        words.map(|word| text[word].iter().collect()).collect()
    }

    #[test]
    fn only_words_are_looked_up() {
        assert_eq!(words("Teh cat, (sat)!"), ["Teh", "cat", "sat"]);
        assert_eq!(
            words("well-known  don't\n'don’t'"),
            ["well", "known", "don't", "don’t"]
        );
        assert_eq!(words("naïve Über"), ["naïve", "Über"]);
        assert_eq!(words("cafe\u{301}s are nai\u{308}ve"), ["are"]);
        assert_eq!(words("a b ab. cd"), ["ab", "cd"]);
        for none in [
            "",
            " ",
            "' ''",
            "NASA",
            "RustyBrowser",
            "3rd",
            "me@example.com",
            "example.com",
            "https://example.com/teh",
            "C:\\teh",
            "snake_case",
            "#tag",
            "кот",
            "猫",
        ] {
            assert_eq!(words(none), [""; 0], "{none}");
        }
    }

    #[test]
    fn white_space_that_is_not_shown_counts() {
        let place = |written, shown, at| written_place(written, shown, at);
        assert_eq!(place("teh cat", "teh cat", 4), Some(4));
        assert_eq!(place("teh cat", "teh cat", 7), Some(7));
        assert_eq!(place("  teh \n cat", "teh cat", 0), Some(2));
        assert_eq!(place("  teh \n cat", "teh cat", 4), Some(8));
        assert_eq!(place("😀 teh", "😀 teh", 2), Some(3));
        assert_eq!(place("teh", "TEH", 1), None);
        assert_eq!(place("teh", "teh", 4), None);
    }
}
