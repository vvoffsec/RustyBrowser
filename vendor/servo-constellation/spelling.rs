/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What the person has chosen for the checks of their spelling. Pages check it in their own
//! processes, so that none of the text leaves them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use servo_base::generic_channel::GenericCallback;
use servo_base::id::PipelineId;
use servo_constellation_traits::spelling::WrongWord;

/// The words that are right although they're in no dictionary. Nothing if nobody should check.
type OwnWords = Option<BTreeSet<String>>;

struct Choice {
    words: OwnWords,
    /// The pages where the person has been in a field.
    pages: BTreeMap<PipelineId, GenericCallback<OwnWords>>,
}

static CHOICE: Mutex<Choice> = Mutex::new(Choice {
    words: None,
    pages: BTreeMap::new(),
});

pub fn choose(words: OwnWords) {
    let choice = &mut *CHOICE.lock().unwrap_or_else(PoisonError::into_inner);
    if choice.words != words {
        choice.words = words;
        let words = &choice.words;
        choice
            .pages
            .retain(|_, page| page.send(words.clone()).is_ok());
    }
}

/// This page hears of the choice now, and of each change.
pub(crate) fn tell(page: PipelineId, answer: GenericCallback<OwnWords>) {
    let mut choice = CHOICE.lock().unwrap_or_else(PoisonError::into_inner);
    if answer.send(choice.words.clone()).is_ok() {
        choice.pages.insert(page, answer);
    }
}

pub(crate) fn forget_page(page: PipelineId) {
    let mut choice = CHOICE.lock().unwrap_or_else(PoisonError::into_inner);
    choice.pages.remove(&page);
}

/// The word that the person has opened a menu on.
#[derive(Clone, Debug)]
pub struct Wrong {
    pub word: WrongWord,
    pub(crate) page: GenericCallback<usize>,
}

impl Wrong {
    /// Puts the suggestion with this number in its place, unless the page has changed since.
    pub fn correct(&self, number: usize) {
        let _ = self.page.send(number);
    }
}
