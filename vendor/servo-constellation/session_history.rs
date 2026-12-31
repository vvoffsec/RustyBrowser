/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::cmp::PartialEq;
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use embedder_traits::ViewportDetails;
use log::debug;
use servo_base::id::{BrowsingContextId, HistoryStateId, PipelineId, WebViewId};
use servo_constellation_traits::{LoadData, TraversalDirection};
use servo_url::ServoUrl;

use crate::browsingcontext::NewBrowsingContextInfo;
use crate::constellation::BrowsingContextGroup;

/// Represents the joint session history
/// <https://html.spec.whatwg.org/multipage/#joint-session-history>
#[derive(Debug)]
pub struct JointSessionHistory {
    /// Diffs used to traverse to past entries. Oldest entries are at the back,
    /// the most recent entries are at the front.
    pub past: Vec<SessionHistoryDiff>,

    /// Diffs used to traverse to future entries. Oldest entries are at the back,
    /// the most recent entries are at the front.
    pub future: Vec<SessionHistoryDiff>,
}

impl JointSessionHistory {
    pub fn new() -> JointSessionHistory {
        JointSessionHistory {
            past: Vec::new(),
            future: Vec::new(),
        }
    }

    pub fn history_length(&self) -> usize {
        self.past.len() + 1 + self.future.len()
    }

    pub fn push_diff(&mut self, diff: SessionHistoryDiff) -> Vec<SessionHistoryDiff> {
        debug!("pushing a past entry; removing future");
        self.past.push(diff);
        std::mem::take(&mut self.future)
    }

    /// The way back to the page that the browsing context still shows, if a step has moved the
    /// history away from it.
    pub fn way_to(
        &self,
        context_id: BrowsingContextId,
        shown: PipelineId,
    ) -> Option<TraversalDirection> {
        let leads_to_shown = |diff: &SessionHistoryDiff, is_forward| match diff {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                old_reloader,
                new_reloader,
            } => {
                let entry = if is_forward {
                    new_reloader
                } else {
                    old_reloader
                };
                *browsing_context_id == context_id && entry.pipeline_id() == shown
            }
            _ => false,
        };
        let steps = |diffs: &[SessionHistoryDiff], is_forward| {
            let before = diffs
                .iter()
                .rev()
                .position(|diff| leads_to_shown(diff, is_forward))?;
            Some(before + 1)
        };
        steps(&self.future, true)
            .map(TraversalDirection::Forward)
            .or_else(|| steps(&self.past, false).map(TraversalDirection::Back))
    }

    /// Drops the oldest entries if there are more than `most`.
    pub fn forget_oldest(&mut self, most: usize) {
        let too_many = self.history_length().saturating_sub(most);
        self.past.drain(..too_many.min(self.past.len()));
    }

    pub fn replace_reloader(&mut self, old_reloader: NeedsToReload, new_reloader: NeedsToReload) {
        for diff in self.past.iter_mut().chain(self.future.iter_mut()) {
            diff.replace_reloader(&old_reloader, &new_reloader);
        }
    }

    /// Puts a new document in the place of the one that `replaced` stands for. The new one only
    /// gets the current entry. The other entries of the old document hold its addresses, so they
    /// stay with it, and `closed` loads it again when someone goes there.
    pub fn replace_document(
        &mut self,
        browsing_context_id: BrowsingContextId,
        replaced: &NeedsToReload,
        closed: &ClosedPage,
        new_pipeline_id: PipelineId,
    ) {
        for (diffs, is_past) in [(&mut self.past, true), (&mut self.future, false)] {
            // The document can be on both sides of the new one. They're loaded one at a time, so
            // each side gets an id of its own.
            let old_id = PipelineId::new();
            let mut closed = closed.clone();
            // What the entry shows that is next to `diff`, on the side of the new document.
            let mut nearer = NeedsToReload::No(new_pipeline_id);
            for diff in diffs.iter_mut().rev() {
                let (SessionHistoryDiff::Pipeline {
                    pipeline_reloader,
                    old_url,
                    new_url,
                    ..
                }
                | SessionHistoryDiff::Hash {
                    pipeline_reloader,
                    old_url,
                    new_url,
                    ..
                }) = diff
                else {
                    diff.replace_reloader(replaced, &nearer);
                    continue;
                };
                if pipeline_reloader != replaced {
                    continue;
                }
                closed.url = if is_past { old_url } else { new_url }.clone();
                let farther = NeedsToReload::Yes(old_id, closed.clone());
                if nearer.alive_pipeline_id().is_none() {
                    *pipeline_reloader = farther.clone();
                } else {
                    let (old_reloader, new_reloader) = if is_past {
                        (farther.clone(), nearer)
                    } else {
                        (nearer, farther.clone())
                    };
                    *diff = SessionHistoryDiff::BrowsingContext {
                        browsing_context_id,
                        old_reloader,
                        new_reloader,
                    };
                }
                nearer = farther;
            }
        }
    }

    /// The history states that someone can still go to.
    pub fn history_states(&self) -> HashSet<HistoryStateId> {
        self.past
            .iter()
            .chain(&self.future)
            .filter_map(|diff| match diff {
                SessionHistoryDiff::Pipeline {
                    old_history_state_id,
                    new_history_state_id,
                    ..
                } => Some([*old_history_state_id, Some(*new_history_state_id)]),
                _ => None,
            })
            .flatten()
            .flatten()
            .collect()
    }

    pub fn replace_history_state(
        &mut self,
        pipeline_id: PipelineId,
        history_state_id: HistoryStateId,
        url: ServoUrl,
    ) {
        if let Some(SessionHistoryDiff::Pipeline {
            new_history_state_id,
            new_url,
            ..
        }) = self.past.iter_mut().find(|diff| match diff {
            SessionHistoryDiff::Pipeline {
                pipeline_reloader: NeedsToReload::No(id),
                ..
            } => pipeline_id == *id,
            _ => false,
        }) {
            *new_history_state_id = history_state_id;
            *new_url = url.clone();
        }

        if let Some(SessionHistoryDiff::Pipeline {
            old_history_state_id,
            old_url,
            ..
        }) = self.future.iter_mut().find(|diff| match diff {
            SessionHistoryDiff::Pipeline {
                pipeline_reloader: NeedsToReload::No(id),
                ..
            } => pipeline_id == *id,
            _ => false,
        }) {
            *old_history_state_id = Some(history_state_id);
            *old_url = url;
        }
    }

    pub fn remove_entries_for_browsing_context(&mut self, context_id: BrowsingContextId) {
        debug!("{}: Removing entries for browsing context", context_id);
        self.past
            .retain(|diff| diff.browsing_context_id() != context_id);
        self.future
            .retain(|diff| diff.browsing_context_id() != context_id);
    }
}

/// Represents a pending change in a session history, that will be applied
/// once the new pipeline has loaded and completed initial layout / paint.
#[derive(Debug)]
pub struct SessionHistoryChange {
    /// The browsing context to change.
    pub browsing_context_id: BrowsingContextId,

    /// The top-level browsing context ancestor.
    pub webview_id: WebViewId,

    /// The pipeline for the document being loaded.
    pub new_pipeline_id: PipelineId,

    /// The old pipeline that the new pipeline should replace.
    pub replace: Option<NeedsToReload>,

    /// Holds data for not-yet constructed browsing contexts that are not
    /// easily available when they need to be constructed.
    pub new_browsing_context_info: Option<NewBrowsingContextInfo>,

    /// The size and hidpi scale factor of the viewport for the browsing context.
    pub viewport_details: ViewportDetails,
}

/// Represents a pipeline or discarded pipeline in a history entry.
#[derive(Clone, Debug)]
pub enum NeedsToReload {
    /// Represents a pipeline that has not been discarded
    No(PipelineId),
    /// Represents a pipeline that has been discarded and must be reloaded with the given `LoadData`
    /// if ever traversed to.
    Yes(PipelineId, ClosedPage),
}

/// A page that is loaded again when someone goes back to it.
#[derive(Clone, Debug)]
pub struct ClosedPage {
    /// All entries of the page share this, because it can be large. It has the address of the first
    /// load.
    pub load_data: Arc<LoadData>,
    /// The address to load.
    pub url: ServoUrl,
    /// Whether it had an origin of its own and not that of its address, like every sandboxed page.
    pub is_sandboxed: bool,
    /// The pages that it could reach, and can again.
    pub group: Rc<RefCell<BrowsingContextGroup>>,
}

impl fmt::Display for NeedsToReload {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            NeedsToReload::No(pipeline_id) => write!(fmt, "Alive({})", pipeline_id),
            NeedsToReload::Yes(pipeline_id, ..) => write!(fmt, "Dead({})", pipeline_id),
        }
    }
}

impl NeedsToReload {
    pub fn pipeline_id(&self) -> PipelineId {
        match *self {
            NeedsToReload::No(pipeline_id) | NeedsToReload::Yes(pipeline_id, _) => pipeline_id,
        }
    }

    pub fn alive_pipeline_id(&self) -> Option<PipelineId> {
        match *self {
            NeedsToReload::No(pipeline_id) => Some(pipeline_id),
            NeedsToReload::Yes(..) => None,
        }
    }
}

// Custom `PartialEq` that only compares the `PipelineId`s of the same variants while ignoring `LoadData`
impl PartialEq for NeedsToReload {
    fn eq(&self, other: &NeedsToReload) -> bool {
        match *self {
            NeedsToReload::No(pipeline_id) => match *other {
                NeedsToReload::No(other_pipeline_id) => pipeline_id == other_pipeline_id,
                _ => false,
            },
            NeedsToReload::Yes(pipeline_id, _) => match *other {
                NeedsToReload::Yes(other_pipeline_id, _) => pipeline_id == other_pipeline_id,
                _ => false,
            },
        }
    }
}

/// Represents a the difference between two adjacent session history entries.
#[derive(Debug)]
pub enum SessionHistoryDiff {
    /// Represents a diff where the active pipeline of an entry changed.
    BrowsingContext {
        /// The browsing context whose pipeline changed
        browsing_context_id: BrowsingContextId,
        /// The previous pipeline (used when traversing into the past)
        old_reloader: NeedsToReload,
        /// The next pipeline (used when traversing into the future)
        new_reloader: NeedsToReload,
    },
    /// Represents a diff where the active state of a pipeline changed.
    Pipeline {
        /// The browsing context that shows the pipeline.
        browsing_context_id: BrowsingContextId,
        /// The pipeline whose history state changed.
        pipeline_reloader: NeedsToReload,
        /// The old history state id.
        old_history_state_id: Option<HistoryStateId>,
        /// The old url
        old_url: ServoUrl,
        /// The new history state id.
        new_history_state_id: HistoryStateId,
        /// The new url
        new_url: ServoUrl,
    },
    Hash {
        browsing_context_id: BrowsingContextId,
        pipeline_reloader: NeedsToReload,
        old_url: ServoUrl,
        new_url: ServoUrl,
    },
}

impl SessionHistoryDiff {
    fn browsing_context_id(&self) -> BrowsingContextId {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            }
            | SessionHistoryDiff::Pipeline {
                browsing_context_id,
                ..
            }
            | SessionHistoryDiff::Hash {
                browsing_context_id,
                ..
            } => browsing_context_id,
        }
    }

    /// Returns the old pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_old_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref old_reloader, ..
            } => match *old_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Returns the new pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_new_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref new_reloader, ..
            } => match *new_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Replaces all occurances of the replaced pipeline with a new pipeline
    pub fn replace_reloader(
        &mut self,
        replaced_reloader: &NeedsToReload,
        reloader: &NeedsToReload,
    ) {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref mut old_reloader,
                ref mut new_reloader,
                ..
            } => {
                if *old_reloader == *replaced_reloader {
                    *old_reloader = reloader.clone();
                }
                if *new_reloader == *replaced_reloader {
                    *new_reloader = reloader.clone();
                }
            }
            SessionHistoryDiff::Pipeline {
                ref mut pipeline_reloader,
                ..
            } => {
                if *pipeline_reloader == *replaced_reloader {
                    *pipeline_reloader = reloader.clone();
                }
            }
            SessionHistoryDiff::Hash {
                ref mut pipeline_reloader,
                ..
            } => {
                if *pipeline_reloader == *replaced_reloader {
                    *pipeline_reloader = reloader.clone();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{Index, PipelineNamespace, PipelineNamespaceId, TEST_BROWSING_CONTEXT_ID};

    use super::*;

    fn url(address: &str) -> ServoUrl {
        ServoUrl::parse("https://a.example")
            .unwrap()
            .join(address)
            .unwrap()
    }

    fn state(number: u32) -> HistoryStateId {
        HistoryStateId {
            namespace_id: PipelineNamespaceId(5),
            index: Index::new(number).unwrap(),
        }
    }

    fn push(page: PipelineId, from: (u32, &str), to: (u32, &str)) -> SessionHistoryDiff {
        SessionHistoryDiff::Pipeline {
            browsing_context_id: TEST_BROWSING_CONTEXT_ID,
            pipeline_reloader: NeedsToReload::No(page),
            old_history_state_id: Some(state(from.0)),
            old_url: url(from.1),
            new_history_state_id: state(to.0),
            new_url: url(to.1),
        }
    }

    fn open(frame: BrowsingContextId, from: PipelineId, to: PipelineId) -> SessionHistoryDiff {
        SessionHistoryDiff::BrowsingContext {
            browsing_context_id: frame,
            old_reloader: NeedsToReload::No(from),
            new_reloader: NeedsToReload::No(to),
        }
    }

    fn hash(frame: BrowsingContextId, page: PipelineId) -> SessionHistoryDiff {
        SessionHistoryDiff::Hash {
            browsing_context_id: frame,
            pipeline_reloader: NeedsToReload::No(page),
            old_url: url("/frame"),
            new_url: url("/frame#part"),
        }
    }

    /// Which page and address each step leads from and to. Pages that load again have no name.
    fn describe(diffs: &[SessionHistoryDiff], names: &[(PipelineId, &str)]) -> Vec<String> {
        let describe = |entry: &NeedsToReload| match entry {
            NeedsToReload::No(id) => names.iter().find(|(page, _)| page == id).unwrap().1.into(),
            NeedsToReload::Yes(_, closed) => closed.url.path().to_owned(),
        };
        diffs
            .iter()
            .map(|diff| match diff {
                SessionHistoryDiff::BrowsingContext {
                    old_reloader,
                    new_reloader,
                    ..
                } => format!("{} to {}", describe(old_reloader), describe(new_reloader)),
                SessionHistoryDiff::Pipeline {
                    pipeline_reloader: page,
                    old_url,
                    new_url,
                    ..
                }
                | SessionHistoryDiff::Hash {
                    pipeline_reloader: page,
                    old_url,
                    new_url,
                    ..
                } => format!(
                    "{}: {} to {}",
                    describe(page),
                    old_url.path(),
                    new_url.path()
                ),
            })
            .collect()
    }

    #[test]
    fn the_way_back_to_the_shown_page_is_known() {
        PipelineNamespace::install(PipelineNamespaceId(6));
        let [first, second, third, in_frame] = [(); 4].map(|()| PipelineId::new());
        let tab = TEST_BROWSING_CONTEXT_ID;
        let mut history = JointSessionHistory::new();
        history.past = vec![open(tab, first, second)];
        history.future = vec![
            open(tab, second, third),
            hash(BrowsingContextId::new(), in_frame),
        ];
        let way_to = |shown| history.way_to(tab, shown);
        assert!(matches!(way_to(first), Some(TraversalDirection::Back(1))));
        assert!(way_to(second).is_none());
        assert!(matches!(
            way_to(third),
            Some(TraversalDirection::Forward(2))
        ));
        assert!(way_to(in_frame).is_none());
    }

    #[test]
    fn a_replaced_page_keeps_its_other_entries() {
        PipelineNamespace::install(PipelineNamespaceId(5));
        let [before, old, after, in_frame, new] = [(); 5].map(|()| PipelineId::new());
        let frame = BrowsingContextId::new();
        let names = [
            (before, "before"),
            (after, "after"),
            (in_frame, "frame"),
            (new, "new"),
        ];
        // The entries of the old page are /1 to /5, and the current one is /3.
        let mut history = JointSessionHistory::new();
        history.past = vec![
            open(TEST_BROWSING_CONTEXT_ID, before, old),
            push(old, (1, "/1"), (2, "/2")),
            hash(frame, in_frame),
            push(old, (2, "/2"), (3, "/3")),
        ];
        history.future = vec![
            open(TEST_BROWSING_CONTEXT_ID, old, after),
            push(old, (4, "/4"), (5, "/5")),
            push(old, (3, "/3"), (4, "/4")),
        ];
        let closed = ClosedPage {
            load_data: Arc::new(LoadData::new_for_new_unrelated_webview(url("/3"))),
            url: url("/3"),
            is_sandboxed: false,
            group: Rc::default(),
        };
        let replaced = NeedsToReload::No(old);
        history.replace_document(TEST_BROWSING_CONTEXT_ID, &replaced, &closed, new);

        assert_eq!(
            describe(&history.past, &names),
            [
                "before to /1",
                "/1: /1 to /2",
                "frame: /frame to /frame",
                "/2 to new"
            ]
        );
        assert_eq!(
            describe(&history.future, &names),
            ["/5 to after", "/5: /4 to /5", "new to /4"]
        );
        // `closed` and the six places above that name an address of the old page share one load.
        assert_eq!(Arc::strong_count(&closed.load_data), 7);
        assert_eq!(
            history.history_states(),
            HashSet::from([1, 2, 4, 5].map(state))
        );

        // A page that is loaded again takes over the entries on its side only.
        let SessionHistoryDiff::BrowsingContext { old_reloader, .. } = &history.past[3] else {
            unreachable!();
        };
        history.replace_reloader(old_reloader.clone(), NeedsToReload::No(before));
        assert_eq!(describe(&history.past, &names)[1], "before: /1 to /2");
        assert_eq!(describe(&history.future, &names)[1], "/5: /4 to /5");

        history.remove_entries_for_browsing_context(frame);
        assert_eq!(history.history_length(), 7);
    }
}
