/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What websites may do once the person has allowed it. The window keeps the answers and asks for new
//! ones. Which website it is comes from the constellation, never from the page.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use embedder_traits::{GeolocationError, GeolocationResult};
use log::warn;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::{Permission, WebsiteNote};

use crate::captures;
use crate::questions::{self, Asker};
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
    /// Only the camera and the microphone can come together.
    pub permissions: BTreeSet<Permission>,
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

/// Answers that only count as long as the tab shows this page. They go before the others.
static FOR_NOW: Mutex<ForNow> = Mutex::new(BTreeMap::new());

static CHOSEN: Mutex<BTreeMap<(String, Permission), bool>> = Mutex::new(BTreeMap::new());
static NOTES: Mutex<Vec<Note>> = Mutex::new(Vec::new());
static WISHES: Mutex<Vec<PositionWish>> = Mutex::new(Vec::new());

type ForNow = BTreeMap<(PipelineId, String, Permission), bool>;

fn for_now() -> MutexGuard<'static, ForNow> {
    FOR_NOW.lock().unwrap_or_else(PoisonError::into_inner)
}

fn chosen() -> MutexGuard<'static, BTreeMap<(String, Permission), bool>> {
    CHOSEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Replaces all answers of the person, by the origin of the website.
pub fn choose(answers: BTreeMap<(String, Permission), bool>) {
    *chosen() = answers;
    review();
}

/// A yes that only counts as long as the tab shows the page that it showed for the question.
pub fn allow_for_now(asked: Asked) {
    if !questions::is_shown(asked.tab, &asked.asker) {
        return;
    }
    for permission in asked.permissions {
        let key = (asked.asker.main_page, asked.origin.clone(), permission);
        for_now().insert(key, true);
    }
    asked.answer.send(true);
}

/// Ends all use of the camera and the microphone in this tab. Its page can't begin again without a
/// question, or at all if it may always use them.
pub fn stop_captures(tab: WebViewId) {
    let mut ended = BTreeSet::new();
    captures::keep(|capture| {
        if capture.tab == tab {
            ended.insert((capture.origin.clone(), capture.permission));
        }
        capture.tab != tab
    });
    let Some(page) = questions::shown_page(tab) else {
        return;
    };
    for (origin, permission) in ended {
        let is_always = of_website(&origin, permission).is_some();
        let key = (page.main_page, origin, permission);
        if is_always {
            for_now().insert(key, false);
        } else {
            for_now().remove(&key);
        }
    }
}

/// The tab has left this page.
pub(crate) fn forget_page(main_page: PipelineId) {
    for_now().retain(|(page, ..), _| *page != main_page);
}

/// What the person has answered. Nothing if that's still open.
pub(crate) fn of(tab: WebViewId, origin: &str, permission: Permission) -> Option<bool> {
    let page = questions::shown_page(tab)?.main_page;
    let key = (page, origin.to_owned(), permission);
    let now = for_now().get(&key).copied();
    now.or_else(|| of_website(origin, permission))
}

fn of_website(origin: &str, permission: Permission) -> Option<bool> {
    chosen().get(&(origin.to_owned(), permission)).copied()
}

/// What isn't allowed any more ends at once.
fn review() {
    captures::keep(|it| of(it.tab, &it.origin, it.permission) == Some(true));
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
