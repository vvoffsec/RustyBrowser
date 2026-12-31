/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What websites may do once the person has allowed it. The window keeps the answers and asks for new
//! ones. Which website it is comes from the constellation, never from the page.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use embedder_traits::{GeolocationError, GeolocationResult};
use log::warn;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::WebViewId;
use servo_constellation_traits::{Permission, WebsiteNote};

use crate::questions::Asker;
use crate::slot::Slot;

/// More than a website has to say at once.
const MOST_NOTES: usize = 10;
const MOST_WISHES: usize = 100;

pub struct Asked {
    pub tab: WebViewId,
    /// The page that the tab showed then.
    pub asker: Asker,
    /// Such as `https://example.com`.
    pub origin: String,
    pub permission: Permission,
    pub answer: Reply,
}

/// Leads back to the page. Dropping it leaves the question open, so that the page can ask again.
pub struct Reply(Option<GenericCallback<Option<bool>>>);

impl Reply {
    pub(crate) fn new(page: GenericCallback<Option<bool>>) -> Self {
        Self(Some(page))
    }

    pub fn send(mut self, is_allowed: bool) {
        self.answer(Some(is_allowed));
    }

    fn answer(&mut self, is_allowed: Option<bool>) {
        if let Some(page) = self.0.take()
            && let Err(error) = page.send(is_allowed)
        {
            warn!("The answer about a permission didn't reach its page: {error:?}");
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.answer(None);
    }
}

/// Something that a website tells the person outside of its page.
pub struct Note {
    pub tab: WebViewId,
    pub origin: String,
    pub note: WebsiteNote,
}

/// A page with permission wants to know where the computer is.
pub struct PositionWish {
    pub is_exact: bool,
    pub(crate) answer: GenericCallback<GeolocationResult>,
}

impl PositionWish {
    pub fn send(self, result: GeolocationResult) {
        if let Err(error) = self.answer.send(result) {
            warn!("A position didn't reach its page: {error:?}");
        }
    }
}

pub static ASKED: Slot<Asked> = Slot::new();

static CHOSEN: Mutex<BTreeMap<(String, Permission), bool>> = Mutex::new(BTreeMap::new());
static NOTES: Mutex<Vec<Note>> = Mutex::new(Vec::new());
static WISHES: Mutex<Vec<PositionWish>> = Mutex::new(Vec::new());

fn chosen() -> MutexGuard<'static, BTreeMap<(String, Permission), bool>> {
    CHOSEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Replaces all answers of the person, by the origin of the website.
pub fn choose(answers: BTreeMap<(String, Permission), bool>) {
    *chosen() = answers;
}

/// What the person has answered. Nothing if that's still open.
pub(crate) fn of(origin: &str, permission: Permission) -> Option<bool> {
    chosen().get(&(origin.to_owned(), permission)).copied()
}

/// The window looks for them when `ASKED` calls it.
pub fn take_notes() -> Vec<Note> {
    std::mem::take(&mut *NOTES.lock().unwrap_or_else(PoisonError::into_inner))
}

pub(crate) fn tell(note: Note) {
    let mut notes = NOTES.lock().unwrap_or_else(PoisonError::into_inner);
    if notes.len() < MOST_NOTES {
        notes.push(note);
    }
    drop(notes);
    ASKED.call();
}

/// The window looks for them when `ASKED` calls it.
pub fn take_position_wishes() -> Vec<PositionWish> {
    std::mem::take(&mut *WISHES.lock().unwrap_or_else(PoisonError::into_inner))
}

pub(crate) fn find(wish: PositionWish) {
    let mut wishes = WISHES.lock().unwrap_or_else(PoisonError::into_inner);
    if wishes.len() < MOST_WISHES {
        wishes.push(wish);
        drop(wishes);
        ASKED.call();
    } else {
        drop(wishes);
        wish.send(Err(GeolocationError::position_unavailable("Too many at once")));
    }
}
