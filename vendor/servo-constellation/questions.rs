/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Where the person has answered a dialog of a page. The answer itself goes from the window straight
//! to the page.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use servo_base::id::WebViewId;

static ANSWERED: Mutex<BTreeSet<WebViewId>> = Mutex::new(BTreeSet::new());

fn tabs() -> MutexGuard<'static, BTreeSet<WebViewId>> {
    ANSWERED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The page in this tab may ask once more, because a person has answered its last question. Say so
/// before the page gets the answer. Without it, the page has to wait until the person does something
/// in it.
pub fn answered(tab: WebViewId) {
    tabs().insert(tab);
}

pub(crate) fn take_answer(tab: WebViewId) -> bool {
    tabs().remove(&tab)
}
