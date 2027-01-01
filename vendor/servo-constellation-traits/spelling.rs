/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What a page and the browser process tell each other about a word that may be wrong.

use serde::{Deserialize, Serialize};

/// The person has opened the menu on this word.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WrongWord {
    pub word: String,
    /// The best one comes first. The page hears the number of the one that the person picks.
    pub suggestions: Vec<String>,
}

impl WrongWord {
    /// In letters. Nobody misspells longer words, and looking for similar ones would take long.
    pub const LONGEST: usize = 40;
    pub const MOST_SUGGESTIONS: usize = 5;

    /// Whether the menu can show this. A hacked page could say anything here.
    pub fn is_fine(&self) -> bool {
        let is_fine = |text: &String| {
            let is_part = |letter: char| letter.is_alphabetic() || " -'’.".contains(letter);
            !text.is_empty() && text.chars().count() <= Self::LONGEST && text.chars().all(is_part)
        };
        is_fine(&self.word)
            && self.suggestions.len() <= Self::MOST_SUGGESTIONS
            && self.suggestions.iter().all(is_fine)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_can_only_say_words() {
        let is_fine = |word: &str, suggestions: &[&str]| {
            let suggestions = suggestions.iter().map(|it| it.to_string()).collect();
            let word = word.into();
            WrongWord { word, suggestions }.is_fine()
        };
        assert!(is_fine("teh", &["the", "t eh", "don’t"]));
        assert!(is_fine("teh", &[]));
        assert!(!is_fine("", &[]));
        assert!(!is_fine("example.com/a", &[]));
        assert!(!is_fine("teh", &["line\nline"]));
        assert!(!is_fine("teh", &["\u{202e}eht"]));
        assert!(!is_fine("teh", &["the"; 6]));
        assert!(!is_fine(&"a".repeat(41), &[]));
    }
}
