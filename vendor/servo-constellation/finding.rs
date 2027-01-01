/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Looks for words in a page together with those in its frames, which can be in other processes. All
//! of them mark the words, and one of them has the current place. Once it has no next one, the next
//! page goes on.

use embedder_traits::JavaScriptEvaluationId;
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::finding::{Find, Found, Place, Step};

#[derive(Default)]
pub(crate) struct Searches {
    /// The last one of each tab.
    tabs: FxHashMap<WebViewId, Search>,
    /// Whose answers are missing, also those for older searches.
    asked: FxHashSet<(JavaScriptEvaluationId, PipelineId)>,
}

struct Search {
    id: JavaScriptEvaluationId,
    words: String,
    is_back: bool,
    /// The pages of the tab with what they have found. The main one comes first.
    pages: Vec<(PipelineId, Option<Found>)>,
    /// Which of them has the current place.
    current: usize,
    /// The current place has gone to another page.
    has_gone_on: bool,
    is_done: bool,
}

/// What has to happen after an answer.
#[derive(Default)]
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
        pages: Vec<PipelineId>,
    ) -> (Vec<(PipelineId, Find)>, Option<JavaScriptEvaluationId>) {
        let last = self.tabs.remove(&tab);
        let current = last.as_ref().map(|last| last.pages[last.current].0);
        let current = pages.iter().position(|page| Some(*page) == current);
        let current = current.unwrap_or(0);
        let asks = pages.iter().enumerate().map(|(index, page)| {
            let step = if index == current { step } else { Step::Stay };
            (*page, Find::Words(words.clone(), step))
        });
        let asks = asks.collect();
        self.tabs.insert(
            tab,
            Search {
                id,
                words,
                is_back: step == Step::Back,
                pages: pages.into_iter().map(|page| (page, None)).collect(),
                current,
                has_gone_on: false,
                is_done: false,
            },
        );
        (asks, last.filter(|last| !last.is_done).map(|last| last.id))
    }

    pub(crate) fn has_asked(&mut self, id: JavaScriptEvaluationId, page: PipelineId) {
        self.asked.insert((id, page));
    }

    pub(crate) fn waits_for(&self, id: JavaScriptEvaluationId, page: PipelineId) -> bool {
        self.asked.contains(&(id, page))
    }

    /// The searches that still wait for this page.
    pub(crate) fn waiting_for(&self, page: PipelineId) -> Vec<JavaScriptEvaluationId> {
        let asked = self.asked.iter().filter(|(_, asked)| *asked == page);
        asked.map(|(id, _)| *id).collect()
    }

    pub(crate) fn forget_tab(&mut self, tab: WebViewId) {
        self.tabs.remove(&tab);
    }

    pub(crate) fn answer(
        &mut self,
        tab: WebViewId,
        id: JavaScriptEvaluationId,
        page: PipelineId,
        found: Found,
    ) -> Then {
        let mut then = Then::default();
        self.asked.remove(&(id, page));
        let search = self.tabs.get_mut(&tab).filter(|search| search.id == id);
        let Some(search) = search else {
            return then;
        };
        if search.is_done {
            then.show = found.place.map(|place| (page, place));
            return then;
        }
        let of_page = search.pages.iter_mut().find(|(other, _)| *other == page);
        if let Some((_, known)) = of_page {
            *known = Some(found);
        }
        let all = search.pages.iter().map(|(_, found)| *found);
        let Some(all) = all.collect::<Option<Vec<_>>>() else {
            return then;
        };
        let count = |found: &[Found]| {
            let counts = found.iter().map(|found| found.count);
            counts.fold(0, u32::saturating_add)
        };
        let current = all[search.current];
        if current.number == 0 && !search.has_gone_on {
            let others = (1..=all.len()).map(|far| {
                let far = if search.is_back { all.len() - far } else { far };
                (search.current + far) % all.len()
            });
            if let Some(next) = { others }.find(|index| all[*index].count > 0) {
                let step = if search.is_back { Step::Last } else { Step::First };
                search.has_gone_on = true;
                search.current = next;
                let (page, found) = &mut search.pages[next];
                *found = None;
                then.ask = Some((*page, Find::Words(search.words.clone(), step)));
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
            place: None,
        });
        let page = search.pages[search.current].0;
        then.show = current.place.map(|place| (page, place));
        then
    }
}
