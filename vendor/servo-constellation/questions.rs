/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which pages ask the person something, and where the person has answered. Questions and new
//! addresses reach the window on different ways, so a question can arrive when the next page is
//! there already. The window has to look here first, so that it never asks in the name of another
//! page.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use embedder_traits::EmbedderControlId;
use servo_base::id::{PipelineId, WebViewId};
use servo_url::ServoUrl;
use webrender_api::units::DevicePoint;

use crate::spelling::Wrong;

#[derive(Clone, Debug)]
pub struct Asker {
    /// The main page of the tab. The asker is this page, or one of its frames.
    pub(crate) main_page: PipelineId,
    /// Where the asker comes from. None for a frame without an origin of its own.
    pub address: Option<ServoUrl>,
    /// Where in the tab the person pressed for the menu that the asker wants to show. The mouse can
    /// be over another page by now.
    pub press: Option<DevicePoint>,
    /// The word under this menu that may be wrong.
    pub wrong: Option<Wrong>,
}

/// What happens to a page that wants to be printed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Print {
    /// The person has just pressed something in it.
    Now,
    /// The person has to be asked.
    Ask,
    /// Nothing, but it waits for an end.
    No,
    /// It's only a part of the page in the tab, and can't be printed by itself.
    Part,
}

struct Questions {
    /// The page in this tab may ask once more.
    answered: BTreeSet<WebViewId>,
    shown: BTreeMap<WebViewId, PipelineId>,
    /// What is on its way to the window.
    asked: Vec<(EmbedderControlId, Asker)>,
    /// The tabs whose page wants the whole screen.
    filling: BTreeSet<WebViewId>,
    /// The page or frame that the mouse is over in each tab.
    under_mouse: BTreeMap<WebViewId, PipelineId>,
    /// The tabs whose page wants to be printed.
    prints: BTreeMap<WebViewId, (Print, Asker)>,
    /// Files that the person dropped on this main page, until it takes them.
    dropped: Option<(PipelineId, Vec<PathBuf>)>,
}

static QUESTIONS: Mutex<Questions> = Mutex::new(Questions {
    answered: BTreeSet::new(),
    shown: BTreeMap::new(),
    asked: Vec::new(),
    filling: BTreeSet::new(),
    under_mouse: BTreeMap::new(),
    prints: BTreeMap::new(),
    dropped: None,
});

static PRINT_LISTENER: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

fn questions() -> MutexGuard<'static, Questions> {
    QUESTIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The page in this tab may ask once more, because a person has answered its last question. Say so
/// before the page gets the answer. Without it, the page has to wait until the person does something
/// in it.
pub fn answered(tab: WebViewId) {
    questions().answered.insert(tab);
}

pub(crate) fn take_answer(tab: WebViewId) -> bool {
    questions().answered.remove(&tab)
}

/// Who wants to show this. None if that page was left, so nothing may be shown. Each one can only be
/// looked up once.
pub fn take_asker(id: EmbedderControlId) -> Option<Asker> {
    let asked = &mut questions().asked;
    let place = asked.iter().position(|(asked, _)| *asked == id)?;
    Some(asked.swap_remove(place).1)
}

/// For a question that comes up while this tab still shows the page before.
pub fn shown_page(tab: WebViewId) -> Option<Asker> {
    let main_page = *questions().shown.get(&tab)?;
    Some(Asker {
        main_page,
        address: None,
        press: None,
        wrong: None,
    })
}

/// Whether the tab still shows the page that asked.
pub fn is_shown(tab: WebViewId, asker: &Asker) -> bool {
    questions().shown.get(&tab) == Some(&asker.main_page)
}

/// Whether the page that is shown in this tab wants the whole screen. The next page has to ask
/// again, and the one before may never say that it's over.
pub fn is_filling(tab: WebViewId) -> bool {
    questions().filling.contains(&tab)
}

/// Whether the mouse is still over the page that wants to show this. That page may be too busy to
/// say that it's over, or gone.
pub fn is_under_mouse(id: EmbedderControlId) -> bool {
    questions().under_mouse.get(&id.webview_id) == Some(&id.pipeline_id)
}

pub(crate) fn move_mouse(tab: WebViewId, page: Option<PipelineId>) {
    let under_mouse = &mut questions().under_mouse;
    match page {
        Some(page) => under_mouse.insert(tab, page),
        None => under_mouse.remove(&tab),
    };
}

/// Calls this when a page wants to be printed, on a thread that may not wait.
pub fn listen_for_prints(listener: impl Fn() + Send + Sync + 'static) {
    let _ = PRINT_LISTENER.set(Box::new(listener));
}

/// The pages that want to be printed, except for those that were left.
pub fn take_prints() -> BTreeMap<WebViewId, (Print, Asker)> {
    std::mem::take(&mut questions().prints)
}

/// The person has dropped these files on the page in this tab. It gets them when it next asks for
/// files. Its frames don't.
pub fn drop_files(tab: WebViewId, files: Vec<PathBuf>) {
    let questions = &mut *questions();
    let page = questions.shown.get(&tab);
    questions.dropped = page.map(|page| (*page, files));
}

/// The page doesn't want the files, or there are none any more.
pub fn take_back_files() {
    questions().dropped = None;
}

pub(crate) fn take_files(page: PipelineId) -> Option<Vec<PathBuf>> {
    let dropped = &mut questions().dropped;
    dropped
        .take_if(|(target, _)| *target == page)
        .map(|it| it.1)
}

pub(crate) fn print(tab: WebViewId, print: Print, asker: Asker) {
    questions().prints.insert(tab, (print, asker));
    if let Some(listener) = PRINT_LISTENER.get() {
        listener();
    }
}

pub(crate) fn ask(id: EmbedderControlId, asker: Asker) {
    questions().asked.push((id, asker));
}

pub(crate) fn fill(tab: WebViewId, is_full: bool) {
    let filling = &mut questions().filling;
    if is_full {
        filling.insert(tab);
    } else {
        filling.remove(&tab);
    }
}

/// The tab shows this page now, or none any more. Returns the page before it if that's another one,
/// whose questions are forgotten.
pub(crate) fn show(tab: WebViewId, main_page: Option<PipelineId>) -> Option<PipelineId> {
    let questions = &mut *questions();
    let last = match main_page {
        Some(page) => questions.shown.insert(tab, page),
        None => questions.shown.remove(&tab),
    };
    let last = last.filter(|last| Some(*last) != main_page)?;
    questions.dropped.take_if(|(page, _)| *page == last);
    questions.answered.remove(&tab);
    questions.asked.retain(|(id, _)| id.webview_id != tab);
    questions.filling.remove(&tab);
    questions.under_mouse.remove(&tab);
    questions.prints.remove(&tab);
    Some(last)
}

#[cfg(test)]
mod tests {
    use servo_base::Epoch;
    use servo_base::id::{Index, TEST_NAMESPACE, TEST_PIPELINE_ID};

    use super::*;

    #[test]
    fn a_page_that_was_left_asks_nothing() {
        // Other tests use the usual one at the same time.
        let tab = WebViewId::mock_for_testing(servo_base::id::BrowsingContextId {
            namespace_id: TEST_NAMESPACE,
            index: Index::new(77).unwrap(),
        });
        let next_page = PipelineId {
            namespace_id: TEST_NAMESPACE,
            index: Index::new(78).unwrap(),
        };
        let id = |number| EmbedderControlId {
            webview_id: tab,
            pipeline_id: TEST_PIPELINE_ID,
            index: Epoch(number),
        };
        let asker = Asker {
            main_page: TEST_PIPELINE_ID,
            address: None,
            press: None,
            wrong: None,
        };
        assert_eq!(show(tab, Some(TEST_PIPELINE_ID)), None);
        for number in 0..2 {
            ask(id(number), asker.clone());
        }
        fill(tab, true);
        assert!(is_filling(tab));
        move_mouse(tab, Some(next_page));
        assert!(!is_under_mouse(id(0)));
        move_mouse(tab, Some(TEST_PIPELINE_ID));
        assert!(is_under_mouse(id(0)));
        print(tab, Print::Now, asker);
        // Only the main page gets files, only once, and not after the person took them back.
        let files = vec![PathBuf::from("/file")];
        drop_files(tab, files.clone());
        assert_eq!(take_files(next_page), None);
        assert_eq!(take_files(TEST_PIPELINE_ID), Some(files.clone()));
        assert_eq!(take_files(TEST_PIPELINE_ID), None);
        drop_files(tab, files.clone());
        take_back_files();
        assert_eq!(take_files(TEST_PIPELINE_ID), None);
        drop_files(tab, files);
        let taken = take_asker(id(0)).unwrap();
        assert!(is_shown(tab, &taken));
        assert!(take_asker(id(0)).is_none());
        assert_eq!(show(tab, Some(TEST_PIPELINE_ID)), None);
        assert_eq!(show(tab, Some(next_page)), Some(TEST_PIPELINE_ID));
        assert!(!is_shown(tab, &taken));
        assert_eq!(take_files(TEST_PIPELINE_ID), None);
        assert!(take_asker(id(1)).is_none());
        assert!(!is_filling(tab));
        assert!(!is_under_mouse(id(0)));
        assert!(!take_prints().contains_key(&tab));
        assert_eq!(show(tab, None), Some(next_page));
    }
}
