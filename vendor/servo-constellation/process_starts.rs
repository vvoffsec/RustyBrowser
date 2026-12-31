/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Starts page processes on threads of their own, so that the pages that are already there don't
//! wait for them. What the person looks at comes first, and no tab holds back the others.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ipc_channel::IpcError;
use log::warn;
use servo_base::id::WebViewId;

use crate::process_manager::Process;

/// How many processes start at the same time. Elsewhere than on Windows, a new process can get files
/// that another thread has open at that moment, so there it's one after the other.
const MOST_AT_ONCE: usize = if cfg!(windows) { 4 } else { 1 };

/// A start that takes longer than this no longer keeps others waiting.
const SLOW: Duration = Duration::from_secs(2);

/// How many can be starting together with the slow ones. More would only make each other slower.
const MOST_WITH_SLOW_ONES: usize = 4 * MOST_AT_ONCE;

/// How many starts a tab can have in a row while another one waits.
const MOST_IN_A_ROW: usize = 3;

/// What a process is for.
#[derive(Clone, Copy)]
pub(crate) struct Purpose {
    /// Service workers have none.
    pub(crate) webview_id: Option<WebViewId>,
    pub(crate) is_frame: bool,
    pub(crate) is_hidden: bool,
}

impl Purpose {
    /// The lowest comes first.
    fn urgency(&self) -> (bool, bool) {
        (self.is_hidden, self.is_frame)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum State {
    Waiting,
    Starting,
    Running(Process),
    /// It couldn't start, or isn't needed any more.
    Unwanted,
}

/// A process that may still have to start. If it can't, what it was to get is dropped. That closes
/// its lifeline, as if it had crashed.
pub(crate) struct PageProcess(Arc<Mutex<State>>);

impl PageProcess {
    pub(crate) fn is_waiting(&self) -> bool {
        matches!(*lock(&self.0), State::Waiting)
    }

    pub(crate) fn kill(&mut self) {
        match &mut *lock(&self.0) {
            State::Running(process) => process.kill(),
            state => *state = State::Unwanted,
        }
    }

    pub(crate) fn wait(&mut self) {
        match &mut *lock(&self.0) {
            State::Running(process) => process.wait(),
            state => *state = State::Unwanted,
        }
    }
}

/// It gets a function that tells whether the process is still needed.
type Start = Box<dyn FnOnce(&dyn Fn() -> bool) -> Result<Process, IpcError> + Send>;

struct WaitingStart {
    purpose: Purpose,
    state: Arc<Mutex<State>>,
    start: Start,
}

impl WaitingStart {
    fn run(self) {
        {
            let mut state = lock(&self.state);
            if !matches!(*state, State::Waiting) {
                return;
            }
            *state = State::Starting;
        }
        let is_wanted = || !matches!(*lock(&self.state), State::Unwanted);
        // This thread must never end, see `ProcessStarts::work`.
        let result = catch_unwind(AssertUnwindSafe(|| (self.start)(&is_wanted)))
            .unwrap_or(Err(IpcError::Disconnected));
        let mut state = lock(&self.state);
        match result {
            Ok(process) if matches!(*state, State::Starting) => *state = State::Running(process),
            Ok(mut process) => {
                drop(state);
                process.wait();
            }
            Err(error) => {
                warn!("A process for pages didn't start: {error}");
                *state = State::Unwanted;
            }
        }
    }
}

#[derive(Default)]
struct Queue {
    waiting: Vec<WaitingStart>,
    /// Since when each of the others starts.
    running: Vec<Instant>,
    /// The tabs that had a start and wait for another one. The last one is at the end.
    recent: Vec<Option<WebViewId>>,
    /// How many starts in a row the last tab had.
    in_a_row: usize,
    threads: usize,
}

impl Queue {
    fn next(&mut self) -> Option<WaitingStart> {
        let running = self.running.iter().filter(|since| since.elapsed() < SLOW);
        if running.count() >= MOST_AT_ONCE || self.running.len() >= MOST_WITH_SLOW_ONES {
            return None;
        }
        let is_turn_of_others = self.in_a_row >= MOST_IN_A_ROW;
        let (index, _) = self.waiting.iter().enumerate().min_by_key(|(_, start)| {
            // The turn goes to the tab whose last start is the longest ago.
            let mut recent = self.recent.iter();
            let last_start = recent.position(|tab| *tab == start.purpose.webview_id);
            (
                last_start.filter(|_| is_turn_of_others),
                start.purpose.urgency(),
            )
        })?;
        let start = self.waiting.remove(index);
        let webview_id = start.purpose.webview_id;
        let is_same = self.recent.last() == Some(&webview_id);
        self.in_a_row = if is_same { self.in_a_row + 1 } else { 1 };
        let waiting = self.waiting.iter();
        self.recent.retain(|tab| {
            *tab != webview_id
                && waiting
                    .clone()
                    .any(|start| start.purpose.webview_id == *tab)
        });
        self.recent.push(webview_id);
        Some(start)
    }
}

#[derive(Default)]
pub(crate) struct ProcessStarts {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl ProcessStarts {
    pub(crate) fn add(self: &Arc<Self>, purpose: Purpose, start: Start) -> PageProcess {
        let state = Arc::new(Mutex::new(State::Waiting));
        let mut queue = lock(&self.queue);
        queue.waiting.push(WaitingStart {
            purpose,
            state: state.clone(),
            start,
        });
        self.wake_a_thread(&mut queue);
        PageProcess(state)
    }

    /// The more urgent purpose counts.
    pub(crate) fn add_purpose(&self, process: &PageProcess, purpose: Purpose) {
        for start in &mut lock(&self.queue).waiting {
            if Arc::ptr_eq(&start.state, &process.0) && purpose.urgency() < start.purpose.urgency()
            {
                start.purpose = purpose;
            }
        }
    }

    pub(crate) fn set_hidden(&self, webview_id: WebViewId, is_hidden: bool) {
        for start in &mut lock(&self.queue).waiting {
            if start.purpose.webview_id == Some(webview_id) {
                start.purpose.is_hidden = is_hidden;
            }
        }
    }

    /// Lets go of what is kept for processes that are no longer needed.
    pub(crate) fn forget_unwanted(&self) {
        let is_wanted = |start: &WaitingStart| matches!(*lock(&start.state), State::Waiting);
        lock(&self.queue).waiting.retain(is_wanted);
    }

    fn wake_a_thread(self: &Arc<Self>, queue: &mut Queue) {
        if queue.threads > queue.running.len() {
            self.changed.notify_one();
            return;
        }
        let starts = self.clone();
        let thread = thread::Builder::new().name("ProcessStarter".into());
        match thread.spawn(move || starts.work()) {
            Ok(_) => queue.threads += 1,
            Err(error) => warn!("No thread to start processes: {error}"),
        }
    }

    /// Never returns, because on Linux a process ends together with the thread that started it.
    fn work(self: Arc<Self>) {
        let mut queue = lock(&self.queue);
        loop {
            let Some(start) = queue.next() else {
                let pause = if queue.waiting.is_empty() {
                    Duration::MAX
                } else {
                    // Until one of those that are starting counts as slow.
                    SLOW
                };
                let result = self.changed.wait_timeout(queue, pause);
                queue = result.unwrap_or_else(PoisonError::into_inner).0;
                continue;
            };
            let since = Instant::now();
            queue.running.push(since);
            if !queue.waiting.is_empty() {
                self.wake_a_thread(&mut queue);
            }
            drop(queue);
            start.run();
            queue = lock(&self.queue);
            if let Some(index) = queue.running.iter().position(|other| *other == since) {
                queue.running.swap_remove(index);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};

    use servo_base::id::{BrowsingContextId, Index, TEST_NAMESPACE};

    use super::*;

    const LIMIT: Duration = Duration::from_secs(30);

    fn tab(number: u32) -> Option<WebViewId> {
        Some(WebViewId::mock_for_testing(BrowsingContextId {
            namespace_id: TEST_NAMESPACE,
            index: Index::new(number).unwrap(),
        }))
    }

    fn failure() -> Result<Process, IpcError> {
        Err(IpcError::Disconnected)
    }

    /// Starts nothing, but says its name and lasts until the channel closes.
    fn add(
        starts: &Arc<ProcessStarts>,
        (webview_id, is_frame, is_hidden): (Option<WebViewId>, bool, bool),
        name: &'static str,
        began: &Sender<&'static str>,
    ) -> (PageProcess, Sender<()>) {
        let (end, ended) = channel::<()>();
        let began = began.clone();
        let purpose = Purpose {
            webview_id,
            is_frame,
            is_hidden,
        };
        let start = move |_: &dyn Fn() -> bool| {
            began.send(name).unwrap();
            let _ = ended.recv();
            failure()
        };
        (starts.add(purpose, Box::new(start)), end)
    }

    fn names(began: &Receiver<&'static str>, count: usize) -> Vec<&'static str> {
        (0..count)
            .map(|_| began.recv_timeout(LIMIT).unwrap())
            .collect()
    }

    #[test]
    fn what_someone_looks_at_starts_first_and_every_tab_has_its_turn() {
        let (front, back, third) = (tab(1), tab(2), tab(3));
        let mut queue = Queue::default();
        let mut add = |webview_id, is_frame, is_hidden| {
            queue.waiting.push(WaitingStart {
                purpose: Purpose {
                    webview_id,
                    is_frame,
                    is_hidden,
                },
                state: Arc::new(Mutex::new(State::Waiting)),
                start: Box::new(|_| failure()),
            })
        };
        add(back, true, true);
        add(back, true, true);
        (0..6).for_each(|_| add(front, true, false));
        add(front, false, false);
        add(back, false, true);
        add(third, true, true);
        let order: Vec<_> = std::iter::from_fn(|| queue.next())
            .map(|start| (start.purpose.webview_id, start.purpose.is_frame))
            .collect();
        let [page, frame] = [(front, false), (front, true)];
        let [other_page, other] = [(back, false), (back, true)];
        let expected = [
            [page, frame, frame, other_page],
            [frame, frame, frame, (third, true)],
        ];
        assert_eq!(order[..8], expected.concat());
        assert_eq!(order[8..], [frame, other, other]);
    }

    #[test]
    fn slow_starts_have_a_limit() {
        let starts = Arc::new(ProcessStarts::default());
        let (sender, began) = channel();
        let now = Instant::now();
        // As if they had begun long ago.
        lock(&starts.queue).running = vec![now - 2 * SLOW; MOST_WITH_SLOW_ONES];
        let waiting = add(&starts, (tab(1), true, false), "other", &sender);
        assert!(lock(&starts.queue).next().is_none());
        lock(&starts.queue).running.pop();
        assert!(lock(&starts.queue).next().is_some());
        drop((waiting, began));
    }

    #[test]
    fn a_panic_does_not_end_the_thread() {
        let starts = Arc::new(ProcessStarts::default());
        let (sender, began) = channel();
        let purpose = Purpose {
            webview_id: None,
            is_frame: false,
            is_hidden: false,
        };
        let process = starts.add(purpose, Box::new(|_| panic!("on purpose")));
        let begin = Instant::now();
        while !matches!(*lock(&process.0), State::Unwanted)
            || !lock(&starts.queue).running.is_empty()
        {
            assert!(begin.elapsed() < LIMIT);
            thread::yield_now();
        }
        let _next = add(&starts, (None, false, false), "next", &sender);
        assert_eq!(names(&began, 1), ["next"]);
        assert_eq!(lock(&starts.queue).threads, 1);
    }

    #[test]
    fn a_slow_start_does_not_hold_up_the_others() {
        let starts = Arc::new(ProcessStarts::default());
        let (sender, began) = channel();
        let webview_id = tab(1);
        let slow: Vec<_> = (0..MOST_AT_ONCE)
            .map(|_| add(&starts, (webview_id, true, false), "slow", &sender))
            .collect();
        assert_eq!(names(&began, MOST_AT_ONCE), ["slow"; MOST_AT_ONCE]);
        let _next = add(&starts, (webview_id, true, false), "next", &sender);
        assert_eq!(began.recv_timeout(SLOW / 4), Err(RecvTimeoutError::Timeout));
        assert_eq!(names(&began, 1), ["next"]);
        drop(slow);
    }

    #[test]
    fn nothing_stays_of_a_process_that_is_no_longer_needed() {
        let starts = Arc::new(ProcessStarts::default());
        let (sender, began) = channel();
        let webview_id = tab(1);
        let mut others: Vec<_> = (0..MOST_AT_ONCE + 100)
            .map(|_| add(&starts, (webview_id, true, false), "other", &sender))
            .collect();
        names(&began, MOST_AT_ONCE);
        for (process, _) in &mut others {
            process.kill();
        }
        starts.forget_unwanted();
        assert!(lock(&starts.queue).waiting.is_empty());
        // Those that waited have let go of everything, and those that had begun can see it.
        let waited = others.iter().filter(|(_, end)| end.send(()).is_err());
        assert_eq!(waited.count(), 100);

        let (is_told, told) = channel();
        let purpose = Purpose {
            webview_id,
            is_frame: false,
            is_hidden: false,
        };
        let start = move |is_wanted: &dyn Fn() -> bool| {
            is_told.send(()).unwrap();
            while is_wanted() {
                thread::yield_now();
            }
            is_told.send(()).unwrap();
            failure()
        };
        let mut process = starts.add(purpose, Box::new(start));
        told.recv_timeout(LIMIT).unwrap();
        process.kill();
        told.recv_timeout(LIMIT).unwrap();
    }
}
