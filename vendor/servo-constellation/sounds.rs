/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which tabs are heard, and which ones the person has muted.
//!
//! The browser process mixes the sound of each page process, and knows which tabs have pages there. So
//! no page has a say in this. Tabs that opened each other can share a process, and then they are only
//! muted together.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rustybrowser_media::sounds::{self, silence};
use servo_base::id::WebViewId;

use crate::slot::Slot;

/// A tab may have begun to be heard, or ended.
pub static CHANGED: Slot<()> = Slot::new();

struct Tabs {
    /// The page processes that each tab uses.
    processes: BTreeMap<WebViewId, BTreeSet<u64>>,
    /// Also those that have closed, because their process can play on for a moment.
    muted: BTreeSet<WebViewId>,
    /// Processes that were silent when their last page went. They can play until they end.
    ended: BTreeSet<u64>,
}

static TABS: Mutex<Tabs> = Mutex::new(Tabs {
    processes: BTreeMap::new(),
    muted: BTreeSet::new(),
    ended: BTreeSet::new(),
});

fn tabs() -> MutexGuard<'static, Tabs> {
    TABS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Tabs {
    fn silenced(&self) -> BTreeSet<u64> {
        let muted = self.muted.iter();
        let processes = muted.filter_map(|tab| self.processes.get(tab));
        processes.flatten().chain(&self.ended).copied().collect()
    }

    fn set_processes(
        &mut self,
        processes: impl Iterator<Item = (WebViewId, u64)>,
        runs: impl Fn(&u64) -> bool,
    ) {
        let silenced = self.silenced();
        self.processes.clear();
        for (tab, process) in processes {
            self.processes.entry(tab).or_default().insert(process);
        }
        let is_used = |process: &u64| self.processes.values().any(|all| all.contains(process));
        let ended = silenced.into_iter().filter(|it| !is_used(it) && runs(it));
        self.ended = ended.collect();
    }
}

/// Calls this from any thread when [`CHANGED`] has something. Call it once, before the first tab.
pub fn listen(listener: impl Fn() + Send + Sync + 'static) {
    CHANGED.listen(listener);
    sounds::listen(|| CHANGED.put(()));
}

/// Mutes a tab, or lets it be heard again. Its next pages are muted too.
pub fn mute(tab: WebViewId, is_muted: bool) {
    let mut tabs = tabs();
    if is_muted {
        tabs.muted.insert(tab);
    } else {
        tabs.muted.remove(&tab);
    }
    silence(tabs.silenced());
}

/// Whether a tab plays something, also while it's muted.
pub fn is_heard(tab: WebViewId) -> bool {
    let tabs = tabs();
    let mut processes = tabs.processes.get(&tab).into_iter().flatten();
    processes.any(|process| sounds::is_heard(*process))
}

/// Pages have come or gone. `runs` says whether a process is still there.
pub(crate) fn set_processes(
    processes: impl Iterator<Item = (WebViewId, u64)>,
    runs: impl Fn(&u64) -> bool,
) {
    let mut tabs = tabs();
    tabs.set_processes(processes, runs);
    silence(tabs.silenced());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_muted_tab_stays_muted_on_its_next_pages() {
        servo_base::id::PipelineNamespace::install(servo_base::id::TEST_NAMESPACE);
        let painter = servo_base::id::PainterId::next();
        let [quiet, loud] = [(); 2].map(|()| WebViewId::new(painter));
        let mut tabs = Tabs {
            processes: BTreeMap::from([(quiet, [1].into()), (loud, [2].into())]),
            muted: [quiet].into(),
            ended: BTreeSet::new(),
        };
        assert_eq!(tabs.silenced(), [1].into());
        tabs.processes.insert(quiet, [1, 3].into());
        assert_eq!(tabs.silenced(), [1, 3].into());
        tabs.set_processes([(loud, 2), (loud, 3)].into_iter(), |_| true);
        assert_eq!(tabs.silenced(), [1].into());
        tabs.muted.clear();
        tabs.set_processes([(quiet, 4)].into_iter(), |_| true);
        assert_eq!(tabs.silenced(), [1].into());
        tabs.set_processes([(quiet, 4)].into_iter(), |process| *process != 1);
        assert_eq!(tabs.silenced(), [].into());
    }
}
