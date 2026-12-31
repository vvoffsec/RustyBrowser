/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Hides ads that are part of a page. The browser process knows what they look like. Most rules are
//! about the name of one class or id, and there are far too many to have them all in every process,
//! so a page asks for those that fit the names in it.

use std::cell::RefCell;

use rustc_hash::FxHashSet;
use servo_arc::Arc;
use servo_base::generic_channel;
use servo_constellation_traits::{ScriptToConstellationChan, ScriptToConstellationMessage};
use servo_url::ServoUrl;
use style::context::QuirksMode;
use style::media_queries::MediaList;
use style::shared_lock::SharedRwLock;
use style::stylesheets::{AllowImportRules, Origin, Stylesheet};
use stylo_atoms::Atom;

/// More than any normal page has.
const MOST_NAMES: usize = 100_000;
/// The checkpoint in the browser process answers no longer questions.
const MOST_AT_ONCE: usize = 10_000;

/// The classes and ids of a page.
#[derive(Default)]
pub(crate) struct Names {
    known: FxHashSet<(char, Atom)>,
    /// Nobody has asked about these yet. They have their `.` or `#` in front.
    new: Vec<String>,
}

impl Names {
    pub(crate) fn add(&mut self, sign: char, name: &Atom) {
        if self.known.len() < MOST_NAMES && self.known.insert((sign, name.clone())) {
            self.new.push(format!("{sign}{name}"));
        }
    }
}

/// What to hide at the start of a page, and whether it has to say which names it has.
pub(crate) fn at_start(
    browser: &ScriptToConstellationChan,
    page: &ServoUrl,
    lock: &SharedRwLock,
) -> (Option<Arc<Stylesheet>>, bool) {
    if !matches!(page.scheme(), "http" | "https") {
        return (None, false);
    }
    ask(browser, page, None, lock)
}

/// What else to hide because of the names that are new in the page.
pub(crate) fn because_of(
    names: &RefCell<Names>,
    browser: &ScriptToConstellationChan,
    page: &ServoUrl,
    lock: &SharedRwLock,
) -> Vec<Arc<Stylesheet>> {
    let new = std::mem::take(&mut names.borrow_mut().new);
    new.chunks(MOST_AT_ONCE)
        .filter_map(|new| ask(browser, page, Some(new.to_vec()), lock).0)
        .collect()
}

/// Waits for the answer, which takes less than a millisecond. Otherwise, ads could be seen for a
/// moment.
fn ask(
    browser: &ScriptToConstellationChan,
    page: &ServoUrl,
    names: Option<Vec<String>>,
    lock: &SharedRwLock,
) -> (Option<Arc<Stylesheet>>, bool) {
    let Some((sender, answer)) = generic_channel::channel() else {
        return (None, false);
    };
    let question = ScriptToConstellationMessage::GetHidingStyle(page.clone(), names, sender);
    if browser.send(question).is_err() {
        return (None, false);
    }
    let Ok((rules, needs_names)) = answer.recv() else {
        return (None, false);
    };
    let sheet = (!rules.is_empty()).then(|| {
        Arc::new(Stylesheet::from_str(
            &rules,
            page.clone().into_url().into(),
            Origin::User,
            Arc::new(lock.wrap(MediaList::empty())),
            lock.clone(),
            None,
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::No,
        ))
    });
    (sheet, needs_names)
}
