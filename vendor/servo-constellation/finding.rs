/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Looks for words in a page together with those in its frames, which can be in other processes. All
//! of them mark the words, and one of them has the current place. Once it has no next one, the next
//! page goes on.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use embedder_traits::JavaScriptEvaluationId;
use servo_base::id::{BrowsingContextId, PipelineId, WebViewId};
use servo_constellation_traits::finding::{Find, Found, Place, Step};

/// How long the page with the current place may take, and how long the others. After that, it counts as
/// a page without the words.
const PATIENCE: Duration = Duration::from_secs(5);
const PATIENCE_WITH_OTHERS: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) struct Searches {
    /// The last one of each tab.
    tabs: HashMap<WebViewId, Search>,
    /// Whose answers are missing, also those for older searches. Each page answers in this order.
    asked: Vec<(JavaScriptEvaluationId, PipelineId, Asked)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Asked {
    /// Which words it has.
    Words,
    /// To show a place in one of its frames.
    Frame,
}

impl From<&Find> for Asked {
    fn from(find: &Find) -> Self {
        match find {
            Find::Words(..) => Self::Words,
            Find::Frame(..) => Self::Frame,
        }
    }
}

/// A page of the tab.
pub(crate) struct Page {
    pub(crate) id: PipelineId,
    pub(crate) frame: BrowsingContextId,
    /// Which one it's in. That comes before it.
    pub(crate) around: Option<usize>,
    /// The page around it says so.
    pub(crate) is_hidden: bool,
    /// None as long as it hasn't answered.
    pub(crate) found: Option<Found>,
}

struct Search {
    id: JavaScriptEvaluationId,
    words: String,
    is_back: bool,
    /// When the last page was asked or has answered.
    since: Instant,
    /// The main one comes first.
    pages: Vec<Page>,
    /// Which of them has the current place.
    current: usize,
    /// The current place has gone to another page.
    has_gone_on: bool,
    is_done: bool,
}

impl Search {
    /// What is known of each page. Nobody sees the words in a hidden frame.
    fn found(&self) -> Vec<Option<Found>> {
        let mut hidden: Vec<bool> = Vec::new();
        for page in &self.pages {
            hidden.push(page.is_hidden || page.around.is_some_and(|around| hidden[around]));
        }
        let pages = self.pages.iter().zip(hidden);
        pages
            .map(|(page, is_hidden)| {
                if is_hidden {
                    Some(Found::default())
                } else {
                    page.found.clone()
                }
            })
            .collect()
    }

    /// The pages that nobody waits for any longer at this time, or when that will be.
    fn late(&self, now: Instant) -> Result<Vec<PipelineId>, Option<Instant>> {
        let found = self.found();
        let has_words = found.iter().flatten().any(|found| found.count > 0);
        let is_current_missing = found[self.current].is_none();
        if is_current_missing && !has_words {
            // There is nowhere else to go, and "not found" could be wrong.
            return Err(None);
        }
        let patience = if is_current_missing || !has_words {
            PATIENCE
        } else {
            PATIENCE_WITH_OTHERS
        };
        let end = self.since + patience;
        if now < end {
            return Err(Some(end));
        }
        let pages = self.pages.iter().zip(&found).enumerate();
        // The others may share a thread with the current one.
        let late = pages.filter(|(index, (_, found))| {
            found.is_none() && (!is_current_missing || *index == self.current)
        });
        Ok(late.map(|(_, (page, _))| page.id).collect())
    }
}

/// What has to happen after an answer.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Then {
    pub(crate) ask: Option<(PipelineId, Find)>,
    pub(crate) tell: Option<Found>,
    /// The page around this one has to move there, too.
    pub(crate) show: Option<(PipelineId, Place)>,
}

impl Searches {
    /// Returns whom to ask for what, and the search that this one ends.
    pub(crate) fn begin(
        &mut self,
        tab: WebViewId,
        id: JavaScriptEvaluationId,
        words: String,
        step: Step,
        pages: Vec<Page>,
    ) -> (Vec<(PipelineId, Find)>, Option<JavaScriptEvaluationId>) {
        let last = self.tabs.remove(&tab);
        // Without words, the last search was over.
        let place = last.as_ref().filter(|last| !last.words.is_empty());
        let place = place.map(|last| last.pages[last.current].id);
        let current = pages.iter().position(|page| Some(page.id) == place);
        let current = current.unwrap_or(0);
        let asks = pages.iter().enumerate().map(|(index, page)| {
            let step = if index == current { step } else { Step::Stay };
            (page.id, Find::Words(words.clone(), step))
        });
        let asks = asks.collect();
        self.tabs.insert(
            tab,
            Search {
                id,
                words,
                is_back: step == Step::Back,
                since: Instant::now(),
                pages,
                current,
                has_gone_on: false,
                is_done: false,
            },
        );
        (asks, last.filter(|last| !last.is_done).map(|last| last.id))
    }

    pub(crate) fn has_asked(&mut self, id: JavaScriptEvaluationId, page: PipelineId, what: Asked) {
        self.asked.push((id, page, what));
    }

    pub(crate) fn waits_for(&self, id: JavaScriptEvaluationId, page: PipelineId) -> bool {
        self.asked
            .iter()
            .any(|(other, asked, _)| (*other, *asked) == (id, page))
    }

    /// What this page was asked, if it was. Each answer only counts once.
    pub(crate) fn has_answered(
        &mut self,
        id: JavaScriptEvaluationId,
        page: PipelineId,
    ) -> Option<Asked> {
        let mut asked = self.asked.iter();
        let index = asked.position(|(other, asked, _)| (*other, *asked) == (id, page))?;
        Some(self.asked.remove(index).2)
    }

    /// The page is gone. Returns the searches that still wait for it, and for what.
    pub(crate) fn forget_page(&mut self, page: PipelineId) -> Vec<(JavaScriptEvaluationId, Asked)> {
        let asked = self.asked.extract_if(.., |(_, asked, _)| *asked == page);
        asked.map(|(id, _, what)| (id, what)).collect()
    }

    /// The pages that have taken too long, or when to look for the next ones.
    pub(crate) fn late(
        &self,
        now: Instant,
    ) -> (
        Vec<(WebViewId, JavaScriptEvaluationId, PipelineId)>,
        Option<Instant>,
    ) {
        let mut all = Vec::new();
        let mut next: Option<Instant> = None;
        for (tab, search) in self.tabs.iter().filter(|(_, search)| !search.is_done) {
            match search.late(now) {
                Ok(late) => all.extend(late.into_iter().map(|page| (*tab, search.id, page))),
                Err(end) => next = next.into_iter().chain(end).min(),
            }
        }
        (all, next)
    }

    pub(crate) fn forget_tab(&mut self, tab: WebViewId) {
        self.tabs.remove(&tab);
    }

    pub(crate) fn answer(
        &mut self,
        tab: WebViewId,
        id: JavaScriptEvaluationId,
        page: PipelineId,
        what: Asked,
        mut found: Found,
    ) -> Then {
        let mut then = Then::default();
        let search = self.tabs.get_mut(&tab).filter(|search| search.id == id);
        let Some(search) = search else {
            return then;
        };
        if what == Asked::Frame {
            then.show = found.place.map(|place| (page, place));
            return then;
        }
        if search.is_done {
            return then;
        }
        search.since = Instant::now();
        if let Some(index) = search.pages.iter().position(|other| other.id == page) {
            // A hacked page can name any number.
            let hidden: HashSet<_> = found.hidden.drain(..).collect();
            let frames = search.pages.iter_mut();
            for frame in frames.filter(|frame| frame.around == Some(index)) {
                frame.is_hidden = hidden.contains(&frame.frame);
            }
            search.pages[index].found = Some(found);
        }
        let Some(all) = search.found().into_iter().collect::<Option<Vec<_>>>() else {
            return then;
        };
        let count = |found: &[Found]| {
            let counts = found.iter().map(|found| found.count);
            counts.fold(0, u32::saturating_add)
        };
        let current = &all[search.current];
        if current.number == 0 && !search.has_gone_on {
            let others = (1..=all.len()).map(|far| {
                let far = if search.is_back { all.len() - far } else { far };
                (search.current + far) % all.len()
            });
            if let Some(next) = { others }.find(|index| all[*index].count > 0) {
                let step = if search.is_back {
                    Step::Last
                } else {
                    Step::First
                };
                search.has_gone_on = true;
                search.current = next;
                let page = &mut search.pages[next];
                page.found = None;
                then.ask = Some((page.id, Find::Words(search.words.clone(), step)));
                return then;
            }
        }
        search.is_done = true;
        let number = match current.number {
            0 => 0,
            number => count(&all[..search.current]).saturating_add(number),
        };
        then.tell = Some(Found {
            number,
            count: count(&all),
            ..Found::default()
        });
        let page = search.pages[search.current].id;
        then.show = current.place.map(|place| (page, place));
        then
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{PipelineNamespace, TEST_NAMESPACE, TEST_WEBVIEW_ID};

    use super::*;

    /// A tab with a main page, and frames in it.
    struct Tab {
        searches: Searches,
        pages: Vec<(PipelineId, BrowsingContextId, Option<usize>)>,
        last: usize,
    }

    impl Tab {
        /// For each page, which one it's in.
        fn new(around: &[Option<usize>]) -> Self {
            PipelineNamespace::install(TEST_NAMESPACE);
            let pages = around.iter();
            Self {
                searches: Searches::default(),
                pages: pages
                    .map(|around| (PipelineId::new(), BrowsingContextId::new(), *around))
                    .collect(),
                last: 0,
            }
        }

        fn id(&self) -> JavaScriptEvaluationId {
            JavaScriptEvaluationId(self.last)
        }

        /// Returns which step each page is asked for.
        fn look_for(&mut self, words: &str, step: Step) -> Vec<Step> {
            self.last += 1;
            let pages = self.pages.iter().map(|(id, frame, around)| Page {
                id: *id,
                frame: *frame,
                around: *around,
                is_hidden: false,
                found: None,
            });
            let (pages, id) = (pages.collect(), self.id());
            let words = words.to_owned();
            let (asks, _) = { &mut self.searches }.begin(TEST_WEBVIEW_ID, id, words, step, pages);
            let steps = asks.iter().map(|(page, find)| {
                self.searches.has_asked(id, *page, find.into());
                let Find::Words(_, step) = find else {
                    panic!("{find:?}");
                };
                *step
            });
            steps.collect()
        }

        fn answer(&mut self, page: usize, found: Found) -> Then {
            let (id, page) = (self.id(), self.pages[page].0);
            let what = { &mut self.searches }.has_answered(id, page).unwrap();
            self.searches.answer(TEST_WEBVIEW_ID, id, page, what, found)
        }

        /// What the person hears once this page has answered.
        fn told(&mut self, page: usize, found: Found) -> Option<[u32; 2]> {
            let then = self.answer(page, found);
            then.tell.map(|found| [found.number, found.count])
        }

        /// The pages that are late after this time.
        fn late(&self, after: Duration) -> Vec<usize> {
            let (late, _) = self.searches.late(Instant::now() + after);
            let pages = late.iter().map(|(.., late)| {
                let mut pages = self.pages.iter();
                pages.position(|(page, ..)| page == late).unwrap()
            });
            pages.collect()
        }

        fn give_up(&mut self, page: usize) -> Then {
            let (id, page) = (self.id(), self.pages[page].0);
            let (words, nothing) = (Asked::Words, Found::default());
            { &mut self.searches }.answer(TEST_WEBVIEW_ID, id, page, words, nothing)
        }
    }

    fn at(number: u32, count: u32) -> Found {
        Found {
            number,
            count,
            ..Found::default()
        }
    }

    fn at_place(number: u32, count: u32) -> Found {
        Found {
            place: Some([1.0, 2.0, 3.0, 4.0]),
            ..at(number, count)
        }
    }

    const SOON: Duration = Duration::from_secs(1);
    const LATER: Duration = Duration::from_secs(10);

    #[test]
    fn the_place_goes_around_through_all_pages() {
        let mut tab = Tab::new(&[None, Some(0), Some(0)]);
        assert_eq!(
            tab.look_for("a", Step::Here),
            [Step::Here, Step::Stay, Step::Stay]
        );
        assert_eq!(tab.told(1, at(0, 0)), None);
        assert_eq!(tab.told(0, at(1, 1)), None);
        assert_eq!(tab.told(2, at(0, 2)), Some([1, 3]));

        // The frame without the words is left out.
        tab.look_for("a", Step::Next);
        tab.answer(0, at(0, 1));
        tab.answer(1, at(0, 0));
        let then = tab.answer(2, at(0, 2));
        let (page, find) = then.ask.unwrap();
        assert!(page == tab.pages[2].0 && find == Find::Words("a".into(), Step::First));
        tab.searches.has_asked(tab.id(), page, Asked::Words);
        assert_eq!(tab.told(2, at(1, 2)), Some([2, 3]));

        // From there, and around to the first page.
        assert_eq!(
            tab.look_for("a", Step::Next),
            [Step::Stay, Step::Stay, Step::Next]
        );
        tab.answer(0, at(0, 1));
        tab.answer(1, at(0, 0));
        let (page, _) = tab.answer(2, at(0, 2)).ask.unwrap();
        assert!(page == tab.pages[0].0);
    }

    #[test]
    fn a_closed_search_leaves_no_place() {
        let mut tab = Tab::new(&[None, Some(0)]);
        tab.look_for("a", Step::Here);
        tab.answer(0, at(0, 0));
        let (page, _) = tab.answer(1, at(0, 1)).ask.unwrap();
        tab.searches.has_asked(tab.id(), page, Asked::Words);
        assert_eq!(tab.told(1, at(1, 1)), Some([1, 1]));
        // More letters go on from the same place.
        assert_eq!(tab.look_for("ab", Step::Here), [Step::Stay, Step::Here]);
        tab.look_for("", Step::Stay);
        assert_eq!(tab.look_for("a", Step::Here), [Step::Here, Step::Stay]);
    }

    #[test]
    fn slow_pages_are_not_empty() {
        let mut tab = Tab::new(&[None, Some(0)]);
        // Nobody knows yet whether the words are there.
        tab.look_for("a", Step::Here);
        assert!(tab.late(LATER).is_empty());
        // The frame could be in the same thread, so it can only answer now.
        assert_eq!(tab.told(0, at(0, 0)), None);
        assert!(tab.late(SOON).is_empty());
        assert_eq!(tab.late(LATER), [1]);
        assert!(tab.answer(1, at(0, 1)).ask.is_some());

        // With words to show, nobody waits long for the rest.
        tab.look_for("", Step::Stay);
        tab.look_for("a", Step::Here);
        tab.answer(0, at(1, 1));
        assert_eq!(tab.late(SOON), [1]);
        assert_eq!(tab.give_up(1).tell, Some(at(1, 1)));
        // It's too late now.
        assert_eq!(tab.answer(1, at_place(1, 1)), Then::default());
        assert!(tab.late(LATER).is_empty());
    }

    #[test]
    fn the_search_goes_on_without_a_page_that_has_hung() {
        let mut tab = Tab::new(&[None, Some(0), Some(0)]);
        tab.look_for("a", Step::Here);
        tab.answer(1, at(0, 1));
        assert!(tab.late(SOON).is_empty());
        // The third one may share its thread.
        assert_eq!(tab.late(LATER), [0]);
        assert_eq!(tab.give_up(0), Then::default());
        assert_eq!(tab.late(SOON), [2]);
        let (page, _) = tab.give_up(2).ask.unwrap();
        assert!(page == tab.pages[1].0);
    }

    #[test]
    fn nobody_waits_for_hidden_frames_or_counts_them() {
        let mut tab = Tab::new(&[None, Some(0), Some(1), Some(0)]);
        tab.look_for("a", Step::Here);
        tab.answer(2, at(0, 5));
        tab.answer(3, at(0, 2));
        let found = Found {
            hidden: vec![tab.pages[1].1],
            ..at(1, 1)
        };
        assert_eq!(tab.told(0, found), Some([1, 3]));
    }

    #[test]
    fn only_pages_that_were_asked_to_move_the_ones_around_them() {
        let mut tab = Tab::new(&[None, Some(0), Some(1)]);
        tab.look_for("a", Step::Here);
        tab.answer(0, at(0, 0));
        tab.answer(2, at(0, 1));
        // The one in the middle doesn't answer in time.
        let (page, _) = tab.give_up(1).ask.unwrap();
        tab.searches.has_asked(tab.id(), page, Asked::Words);
        let then = tab.answer(2, at_place(1, 1));
        assert!(then.show.is_some_and(|(page, _)| page == tab.pages[2].0));
        // It has two questions now, and only the second one is about a place.
        tab.searches
            .has_asked(tab.id(), tab.pages[1].0, Asked::Frame);
        assert_eq!(tab.answer(1, at_place(1, 1)), Then::default());
        let then = tab.answer(1, at_place(0, 0));
        assert!(then.show.is_some_and(|(page, _)| page == tab.pages[1].0));
        let id = tab.id();
        assert!(!tab.searches.waits_for(id, tab.pages[1].0));
    }
}
