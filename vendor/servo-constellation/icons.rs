/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The icons of the pages that the tabs show now.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use servo_base::id::WebViewId;
pub use servo_constellation_traits::Icon;

use crate::slot::Slot;

static ICONS: Mutex<BTreeMap<WebViewId, Arc<Icon>>> = Mutex::new(BTreeMap::new());

/// Has something when a tab has another icon.
pub static CHANGED: Slot<()> = Slot::new();

fn icons() -> MutexGuard<'static, BTreeMap<WebViewId, Arc<Icon>>> {
    ICONS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn icon_in(tab: WebViewId) -> Option<Arc<Icon>> {
    icons().get(&tab).cloned()
}

pub(crate) fn show(tab: WebViewId, icon: Option<Arc<Icon>>) {
    let now = icon.as_ref().map(Arc::as_ptr);
    let before = match icon {
        Some(icon) => icons().insert(tab, icon),
        None => icons().remove(&tab),
    };
    if before.as_ref().map(Arc::as_ptr) != now {
        CHANGED.put(());
    }
}
