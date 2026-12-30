/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Who may use what the browser keeps under a number or an id. The network and storage code
//! gives it to anyone who names the right one, so the checkpoints look here first. There is one
//! list for all checkpoints, because a site can move between processes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use servo_base::id::{HistoryStateId, PipelineNamespaceId, ScriptEventLoopId, WebViewId};

use servo_url::ImmutableOrigin;
use uuid::Uuid;

use crate::site::Site;

/// How many states of `history.pushState` are kept for a site, and how many bytes in all. After
/// that the oldest ones are given up.
const MOST_STATES: usize = 1000;
const MOST_STATE_BYTES: usize = 64 * 1024 * 1024;

/// For how many origins without a name the browser remembers which process they belong to.
const MOST_ORIGINS: usize = 100_000;

/// Who a history state belongs to. A page that someone goes back to can be in a new process, so
/// it belongs to the site, unless there is none.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum StateOwner {
    Site { site: Site, is_private: bool },
    Process(ScriptEventLoopId),
}

impl StateOwner {
    pub(crate) fn new(process: ScriptEventLoopId, site: &Site, is_private: bool) -> Self {
        if site.is_nobody() {
            Self::Process(process)
        } else {
            Self::Site {
                site: site.clone(),
                is_private,
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Claims(Arc<Mutex<Lists>>);

#[derive(Default)]
struct Lists {
    /// The process that makes its own ids with each namespace.
    namespaces: HashMap<PipelineNamespaceId, ScriptEventLoopId>,
    /// The states of each owner with their sizes, the oldest first.
    states: HashMap<StateOwner, VecDeque<(HistoryStateId, usize)>>,
    /// The origins without a name that each process has used. Others can hear of them, for example
    /// with a message.
    origins: HashMap<ScriptEventLoopId, HashSet<ImmutableOrigin>>,
    /// The files, the processes that made them, and whether they are of these origins.
    files: HashMap<Uuid, (ScriptEventLoopId, bool)>,
    /// Tabs that a process has just opened from another tab.
    new_tabs: HashSet<(ScriptEventLoopId, WebViewId, WebViewId)>,
}

impl Claims {
    fn lists(&self) -> MutexGuard<'_, Lists> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn add_namespace(&self, id: PipelineNamespaceId, process: ScriptEventLoopId) {
        self.lists().namespaces.insert(id, process);
    }

    /// Whether `process` makes the ids in this namespace.
    pub(crate) fn has_namespace(
        &self,
        process: ScriptEventLoopId,
        id: PipelineNamespaceId,
    ) -> bool {
        self.lists().namespaces.get(&id) == Some(&process)
    }

    /// Whether `process` may act as `origin`, as far as others have used it before. If nobody has,
    /// it belongs to `process` from now on, unless that has too many. Origins with a name belong
    /// to a site instead.
    pub(crate) fn hold_origin(&self, process: ScriptEventLoopId, origin: &ImmutableOrigin) -> bool {
        if origin.is_tuple() {
            return true;
        }
        let mut lists = self.lists();
        if lists
            .origins
            .iter()
            .any(|(other, origins)| *other != process && origins.contains(origin))
        {
            return false;
        }
        let own = lists.origins.entry(process).or_default();
        if own.len() >= MOST_ORIGINS && !own.contains(origin) {
            return false;
        }
        own.insert(origin.clone());
        true
    }

    /// The process has ended, and so has everything under its origins.
    pub(crate) fn forget_origins(&self, process: ScriptEventLoopId) {
        let mut lists = self.lists();
        lists.origins.remove(&process);
        lists.files.retain(|_, (owner, _)| *owner != process);
    }

    /// Notes that `process` has made a file. Returns false if another process has one with this id.
    pub(crate) fn hold_file(
        &self,
        process: ScriptEventLoopId,
        id: Uuid,
        origin: &ImmutableOrigin,
    ) -> bool {
        let mut lists = self.lists();
        let (owner, _) = lists
            .files
            .entry(id)
            .or_insert((process, !origin.is_tuple()));
        *owner == process
    }

    /// Whether this file is only for another process.
    pub(crate) fn is_foreign_file(&self, process: ScriptEventLoopId, id: Uuid) -> bool {
        self.lists()
            .files
            .get(&id)
            .is_some_and(|(owner, is_nameless)| *owner != process && *is_nameless)
    }

    pub(crate) fn forget_file(&self, id: Uuid) {
        self.lists().files.remove(&id);
    }

    /// Forgets the processes that have ended.
    pub(crate) fn keep_only(&self, running: &HashSet<ScriptEventLoopId>) {
        let mut lists = self.lists();
        lists
            .namespaces
            .retain(|_, process| running.contains(process));
        lists
            .new_tabs
            .retain(|(process, ..)| running.contains(process));
    }

    /// Notes that `owner` keeps a state under this id. Returns the states that have to go to
    /// make room for it, or None if the id isn't one that `process` may use.
    pub(crate) fn set_state(
        &self,
        owner: &StateOwner,
        process: ScriptEventLoopId,
        id: HistoryStateId,
        size: usize,
    ) -> Option<Vec<HistoryStateId>> {
        let mut lists = self.lists();
        let is_new = !lists.has_state(owner, id);
        if size > MOST_STATE_BYTES
            || (is_new && lists.namespaces.get(&id.namespace_id) != Some(&process))
        {
            return None;
        }

        let states = lists.states.entry(owner.clone()).or_default();
        states.retain(|(other, _)| *other != id);
        states.push_back((id, size));
        let mut bytes: usize = states.iter().map(|(_, size)| size).sum();
        let mut given_up = vec![];
        while (states.len() > MOST_STATES || bytes > MOST_STATE_BYTES)
            && let Some((oldest, size)) = states.pop_front()
        {
            bytes -= size;
            given_up.push(oldest);
        }
        Some(given_up)
    }

    pub(crate) fn has_state(&self, owner: &StateOwner, id: HistoryStateId) -> bool {
        self.lists().has_state(owner, id)
    }

    /// Forgets those of the states that `owner` has, and returns them.
    pub(crate) fn remove_states(
        &self,
        owner: &StateOwner,
        ids: &[HistoryStateId],
    ) -> Vec<HistoryStateId> {
        let mut lists = self.lists();
        let Some(states) = lists.states.get_mut(owner) else {
            return vec![];
        };
        let ids: HashSet<_> = ids.iter().collect();
        let mut removed = vec![];
        states.retain(|(id, _)| {
            let remove = ids.contains(id);
            if remove {
                removed.push(*id);
            }
            !remove
        });
        if states.is_empty() {
            lists.states.remove(owner);
        }
        removed
    }

    /// Returns the states that nobody can use after the process has ended.
    pub(crate) fn end_process(&self, process: ScriptEventLoopId) -> Vec<HistoryStateId> {
        self.lists()
            .states
            .remove(&StateOwner::Process(process))
            .into_iter()
            .flatten()
            .map(|(id, _)| id)
            .collect()
    }

    /// Notes that a page of `process` in the tab `opener` has opened the tab `new`.
    pub(crate) fn add_new_tab(
        &self,
        process: ScriptEventLoopId,
        opener: WebViewId,
        new: WebViewId,
    ) {
        self.lists().new_tabs.insert((process, opener, new));
    }

    /// Whether `process` has opened the tab `new` from `opener`. It's only true once.
    pub(crate) fn take_new_tab(
        &self,
        process: ScriptEventLoopId,
        opener: WebViewId,
        new: WebViewId,
    ) -> bool {
        self.lists().new_tabs.remove(&(process, opener, new))
    }
}

impl Lists {
    fn has_state(&self, owner: &StateOwner, id: HistoryStateId) -> bool {
        self.states
            .get(owner)
            .is_some_and(|states| states.iter().any(|(other, _)| *other == id))
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{Index, TEST_WEBVIEW_ID};
    use servo_url::ServoUrl;

    use super::*;

    fn site(address: &str) -> Site {
        Site::for_origin(&ServoUrl::parse(address).unwrap().origin())
    }

    fn state(namespace: u32, number: u32) -> HistoryStateId {
        HistoryStateId {
            namespace_id: PipelineNamespaceId(namespace),
            index: Index::new(number).unwrap(),
        }
    }

    #[test]
    fn history_states_belong_to_a_site() {
        let claims = Claims::default();
        let (first, second) = (ScriptEventLoopId::new(), ScriptEventLoopId::new());
        claims.add_namespace(PipelineNamespaceId(5), first);
        claims.add_namespace(PipelineNamespaceId(6), second);
        let own = StateOwner::new(first, &site("https://a.example"), false);
        let other = StateOwner::new(second, &site("https://b.example"), false);

        assert_eq!(claims.set_state(&own, first, state(5, 1), 9), Some(vec![]));
        assert!(claims.has_state(&own, state(5, 1)));
        assert!(!claims.has_state(&other, state(5, 1)));
        // Neither a state that is there nor one that is still to come can be taken.
        assert_eq!(claims.set_state(&other, second, state(5, 1), 9), None);
        assert_eq!(claims.set_state(&other, second, state(5, 2), 9), None);
        assert!(claims.remove_states(&other, &[state(5, 1)]).is_empty());

        // The site can still use and replace it from a later process.
        claims.keep_only(&HashSet::from([second]));
        let later = ScriptEventLoopId::new();
        let again = StateOwner::new(later, &site("https://www.a.example"), false);
        assert!(claims.has_state(&again, state(5, 1)));
        assert_eq!(
            claims.set_state(&again, later, state(5, 1), 9),
            Some(vec![])
        );
        let private = StateOwner::new(later, &site("https://a.example"), true);
        assert!(!claims.has_state(&private, state(5, 1)));
        assert_eq!(
            claims.remove_states(&again, &[state(5, 1), state(6, 1)]),
            [state(5, 1)]
        );
        assert!(claims.lists().states.is_empty());
    }

    #[test]
    fn an_origin_without_a_name_belongs_to_who_uses_it_first() {
        let claims = Claims::default();
        let (first, second) = (ScriptEventLoopId::new(), ScriptEventLoopId::new());
        let origin = ImmutableOrigin::new_opaque();
        assert!(claims.hold_origin(first, &origin));
        assert!(claims.hold_origin(first, &origin));
        assert!(!claims.hold_origin(second, &origin));
        assert!(claims.hold_origin(second, &ImmutableOrigin::new_opaque()));

        let named = ServoUrl::parse("https://a.example").unwrap().origin();
        assert!(claims.hold_origin(first, &named) && claims.hold_origin(second, &named));

        // The process has no pages any more, but may still have files.
        claims.keep_only(&HashSet::from([second]));
        assert!(!claims.hold_origin(second, &origin));
        claims.forget_origins(first);
        assert!(claims.hold_origin(second, &origin));

        let new = || claims.hold_origin(second, &ImmutableOrigin::new_opaque());
        assert!((2..MOST_ORIGINS).all(|_| new()));
        assert!(!new());
        assert!(claims.hold_origin(second, &origin));
    }

    #[test]
    fn pages_without_a_site_keep_states_to_themselves() {
        let claims = Claims::default();
        let (first, second) = (ScriptEventLoopId::new(), ScriptEventLoopId::new());
        claims.add_namespace(PipelineNamespaceId(5), first);
        let own = StateOwner::new(first, &Site::default(), false);
        let other = StateOwner::new(second, &Site::default(), false);
        claims.set_state(&own, first, state(5, 1), 9).unwrap();
        assert!(!claims.has_state(&other, state(5, 1)));
        assert_eq!(claims.end_process(first), [state(5, 1)]);
        assert!(claims.lists().states.is_empty());
    }

    #[test]
    fn a_site_can_only_keep_so_many_history_states() {
        let claims = Claims::default();
        let process = ScriptEventLoopId::new();
        claims.add_namespace(PipelineNamespaceId(5), process);
        let own = StateOwner::new(process, &site("https://a.example"), false);
        let set = |number, size| claims.set_state(&own, process, state(5, number), size);

        for number in 1..=MOST_STATES as u32 {
            assert_eq!(set(number, 1), Some(vec![]));
        }
        // Replacing one makes it the newest.
        assert_eq!(set(1, 1), Some(vec![]));
        assert_eq!(set(MOST_STATES as u32 + 1, 1), Some(vec![state(5, 2)]));
        assert_eq!(set(3, MOST_STATE_BYTES + 1), None);
        assert_eq!(
            set(3, MOST_STATE_BYTES).map(|given_up| given_up.len()),
            Some(MOST_STATES - 1)
        );
    }

    #[test]
    fn a_new_tab_is_only_new_once() {
        let claims = Claims::default();
        let (process, other) = (ScriptEventLoopId::new(), ScriptEventLoopId::new());
        let tab = TEST_WEBVIEW_ID;
        claims.add_new_tab(process, tab, tab);
        assert!(!claims.take_new_tab(other, tab, tab));
        assert!(claims.take_new_tab(process, tab, tab));
        assert!(!claims.take_new_tab(process, tab, tab));
    }
}
