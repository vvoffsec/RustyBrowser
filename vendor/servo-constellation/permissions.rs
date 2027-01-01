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

/// The camera and the microphone.
const CAPTURES: [Permission; 2] = [Permission::Camera, Permission::Microphone];

struct Answers {
    /// Those that the window keeps, by the origin of the website.
    chosen: BTreeMap<(String, Permission), bool>,
    /// A yes that only counts as long as the tab shows this page.
    for_now: BTreeSet<(PipelineId, String, Permission)>,
    /// What the person has turned off although the website may always use it. Otherwise a page would only
    /// have to load itself again.
    stopped: BTreeSet<(WebViewId, String, Permission)>,
    /// The same for a page that is still there while the next one loads.
    stopped_pages: BTreeSet<(PipelineId, String, Permission)>,
}

static ANSWERS: Mutex<Answers> = Mutex::new(Answers::new());
static NOTES: Mutex<Vec<Note>> = Mutex::new(Vec::new());
static WISHES: Mutex<Vec<PositionWish>> = Mutex::new(Vec::new());

fn answers() -> MutexGuard<'static, Answers> {
    ANSWERS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Answers {
    const fn new() -> Self {
        Self {
            chosen: BTreeMap::new(),
            for_now: BTreeSet::new(),
            stopped: BTreeSet::new(),
            stopped_pages: BTreeSet::new(),
        }
    }

    fn choose(&mut self, chosen: BTreeMap<(String, Permission), bool>) {
        let last = std::mem::replace(&mut self.chosen, chosen);
        let chosen = &self.chosen;
        self.for_now.retain(|(_, origin, permission)| {
            chosen.get(&(origin.clone(), *permission)) != Some(&false)
        });
        let is_as_before = |origin: &str, permission| {
            let key = (origin.to_owned(), permission);
            chosen.get(&key) == last.get(&key)
        };
        self.stopped
            .retain(|(_, origin, permission)| is_as_before(origin, *permission));
        self.stopped_pages
            .retain(|(_, origin, permission)| is_as_before(origin, *permission));
    }

    fn allow(&mut self, tab: WebViewId, page: PipelineId, origin: &str, permission: Permission) {
        self.stopped.remove(&(tab, origin.to_owned(), permission));
        self.stopped_pages
            .remove(&(page, origin.to_owned(), permission));
        self.for_now.insert((page, origin.to_owned(), permission));
    }

    fn stop(&mut self, tab: WebViewId, page: PipelineId, mut origins: BTreeSet<String>) {
        let now = self.for_now.extract_if(.., |(asker, _, permission)| {
            *asker == page && CAPTURES.contains(permission)
        });
        origins.extend(now.map(|(_, origin, _)| origin));
        for origin in origins {
            for permission in CAPTURES {
                if self.chosen.get(&(origin.clone(), permission)) == Some(&true) {
                    self.stopped.insert((tab, origin.clone(), permission));
                }
            }
        }
    }

    /// The next page in the tab may use again what was stopped. `page` is the one that it still shows.
    fn start_over(&mut self, tab: WebViewId, page: Option<PipelineId>) {
        let stopped = self.stopped.extract_if(.., |(stopped, ..)| *stopped == tab);
        let stopped =
            stopped.filter_map(|(_, origin, permission)| Some((page?, origin, permission)));
        self.stopped_pages.extend(stopped);
    }

    fn forget_page(&mut self, page: PipelineId) {
        self.for_now.retain(|(asker, ..)| *asker != page);
        self.stopped_pages.retain(|(stopped, ..)| *stopped != page);
    }

    fn allowed_captures(
        &self,
        tab: WebViewId,
        page: PipelineId,
        origin: &str,
    ) -> BTreeSet<Permission> {
        let allowed = CAPTURES.into_iter();
        // An empty page has the origin of the page that opened it, which its address doesn't say.
        let is_for_now = |permission| {
            let mut now = self.for_now.iter();
            now.any(|(asker, _, allowed)| *asker == page && *allowed == permission)
        };
        allowed
            .filter(|it| is_for_now(*it) || self.of(tab, page, origin, *it) == Some(true))
            .collect()
    }

    fn of(
        &self,
        tab: WebViewId,
        page: PipelineId,
        origin: &str,
        permission: Permission,
    ) -> Option<bool> {
        let origin = || origin.to_owned();
        if self.for_now.contains(&(page, origin(), permission)) {
            return Some(true);
        }
        if self.stopped.contains(&(tab, origin(), permission))
            || self.stopped_pages.contains(&(page, origin(), permission))
        {
            return Some(false);
        }
        self.chosen.get(&(origin(), permission)).copied()
    }
}

/// Replaces all answers of the person, by the origin of the website. What isn't allowed any more ends
/// at once.
pub fn choose(chosen: BTreeMap<(String, Permission), bool>) {
    answers().choose(chosen);
    captures::keep(|it| of(it.tab, &it.origin, it.permission) == Some(true));
}

/// A yes that only counts as long as the tab shows the page that it showed for the question.
pub fn allow_for_now(asked: Asked) {
    let page = asked.asker.main_page;
    for permission in asked.permissions {
        answers().allow(asked.tab, page, &asked.origin, permission);
    }
    // Who leaves a page forgets its answers after that, so this has to look afterwards, too.
    if questions::is_shown(asked.tab, &asked.asker) {
        asked.answer.send(true);
    } else {
        forget_page(page);
    }
}

/// Which of the camera and the microphone the page in this tab may use, whether it does that or not.
pub fn allowed_captures(tab: WebViewId, origin: &str) -> BTreeSet<Permission> {
    let Some(page) = questions::shown_page(tab) else {
        return BTreeSet::new();
    };
    answers().allowed_captures(tab, page.main_page, origin)
}

/// Ends all use of the camera and the microphone in this tab, which shows a page with this origin. The
/// page can't begin again without a question. If it may always use them, it can't at all until the
/// person loads a page in this tab.
pub fn stop_captures(tab: WebViewId, origin: Option<String>) {
    let used = captures::by_website(tab);
    let origins = used.into_iter().map(|(origin, _)| origin).chain(origin);
    if let Some(page) = questions::shown_page(tab) {
        // Before they end, so that none can begin in between.
        answers().stop(tab, page.main_page, origins.collect());
    }
    captures::keep(|capture| capture.tab != tab);
}

/// The person loads a page in this tab, which can use again what they turned off there. Or the tab is
/// gone.
pub fn start_over(tab: WebViewId) {
    let page = questions::shown_page(tab).map(|page| page.main_page);
    answers().start_over(tab, page);
}

/// The tab has left this page.
pub(crate) fn forget_page(main_page: PipelineId) {
    answers().forget_page(main_page);
}

/// What the person has answered. Nothing if that's still open.
pub(crate) fn of(tab: WebViewId, origin: &str, permission: Permission) -> Option<bool> {
    let page = questions::shown_page(tab)?.main_page;
    answers().of(tab, page, origin, permission)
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
        wish.send(Err(GeolocationError::position_unavailable(
            "Too many at once",
        )));
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{PainterId, PipelineNamespace, TEST_NAMESPACE};

    use super::*;

    const HERE: &str = "https://here.example";
    const FRAME: &str = "https://frame.example";
    const LOOK: Permission = Permission::Camera;
    const HEAR: Permission = Permission::Microphone;

    fn chosen(all: &[(&str, Permission, bool)]) -> BTreeMap<(String, Permission), bool> {
        let all = all.iter();
        all.map(|(origin, permission, answer)| ((origin.to_string(), *permission), *answer))
            .collect()
    }

    /// Call it once for each test.
    fn tabs_and_pages() -> ([WebViewId; 2], [PipelineId; 2]) {
        PipelineNamespace::install(TEST_NAMESPACE);
        let painter = PainterId::next();
        let tabs = [(); 2].map(|()| WebViewId::new(painter));
        (tabs, [(); 2].map(|()| PipelineId::new()))
    }

    #[test]
    fn turning_off_takes_back_both_also_what_is_not_used() {
        let ([tab, _], [page, other]) = tabs_and_pages();
        let mut answers = Answers::new();
        for (page, origin, permission) in [
            (page, HERE, LOOK),
            (page, HERE, HEAR),
            (page, FRAME, HEAR),
            (page, HERE, Permission::Location),
            (other, HERE, HEAR),
        ] {
            answers.allow(tab, page, origin, permission);
        }
        assert_eq!(answers.allowed_captures(tab, page, "null"), CAPTURES.into());
        answers.stop(tab, page, BTreeSet::new());
        assert!(answers.allowed_captures(tab, page, HERE).is_empty());
        for (origin, permission) in [(HERE, LOOK), (HERE, HEAR), (FRAME, HEAR)] {
            assert_eq!(answers.of(tab, page, origin, permission), None);
        }
        assert_eq!(
            answers.of(tab, page, HERE, Permission::Location),
            Some(true)
        );
        assert_eq!(answers.of(tab, other, HERE, HEAR), Some(true));
    }

    #[test]
    fn a_page_cannot_turn_on_again_what_the_person_turned_off() {
        let ([tab, other_tab], [page, next]) = tabs_and_pages();
        let mut answers = Answers::new();
        let always = chosen(&[(HERE, LOOK, true), (HERE, HEAR, true), (FRAME, HEAR, true)]);
        answers.choose(always.clone());
        answers.stop(tab, page, [HERE.to_owned()].into());
        // Also on its next page, and if something else in the settings changes.
        answers.choose(always);
        for page in [page, next] {
            assert_eq!(answers.of(tab, page, HERE, LOOK), Some(false));
            assert_eq!(answers.of(tab, page, HERE, HEAR), Some(false));
        }
        assert_eq!(answers.of(tab, next, FRAME, HEAR), Some(true));
        assert_eq!(answers.of(other_tab, next, HERE, HEAR), Some(true));
        // A page can stay for long after the person has typed another address.
        let mut later = Answers::new();
        later.choose(chosen(&[(HERE, HEAR, true)]));
        assert_eq!(later.allowed_captures(tab, page, HERE), [HEAR].into());
        later.stop(tab, page, [HERE.to_owned()].into());
        later.start_over(tab, Some(page));
        assert_eq!(later.of(tab, page, HERE, HEAR), Some(false));
        assert_eq!(later.of(tab, next, HERE, HEAR), Some(true));
        later.forget_page(page);
        assert!(later.stopped_pages.is_empty());
        // A new answer counts.
        answers.allow(tab, next, HERE, LOOK);
        assert_eq!(answers.of(tab, next, HERE, LOOK), Some(true));
        answers.choose(chosen(&[(HERE, HEAR, false)]));
        answers.choose(chosen(&[(HERE, HEAR, true)]));
        assert_eq!(answers.of(tab, next, HERE, HEAR), Some(true));
    }

    #[test]
    fn a_stored_no_ends_a_yes_for_now() {
        let ([tab, _], [page, other]) = tabs_and_pages();
        let mut answers = Answers::new();
        answers.allow(tab, page, HERE, HEAR);
        answers.allow(tab, other, HERE, LOOK);
        answers.choose(chosen(&[(FRAME, HEAR, false)]));
        assert_eq!(answers.of(tab, page, HERE, HEAR), Some(true));
        answers.choose(chosen(&[(HERE, HEAR, false)]));
        assert_eq!(answers.of(tab, page, HERE, HEAR), Some(false));
        assert_eq!(answers.of(tab, other, HERE, LOOK), Some(true));
    }
}
