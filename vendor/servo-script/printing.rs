/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which pages look like on paper at the moment, so that the layout uses the styles for that.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use servo_base::id::PipelineId;

static PRINTING: Mutex<BTreeSet<PipelineId>> = Mutex::new(BTreeSet::new());

pub fn is_printing(page: PipelineId) -> bool {
    let printing = PRINTING.lock().unwrap_or_else(PoisonError::into_inner);
    printing.contains(&page)
}

pub(crate) fn set_printing(page: PipelineId, is_printing: bool) {
    let mut printing = PRINTING.lock().unwrap_or_else(PoisonError::into_inner);
    if is_printing {
        printing.insert(page);
    } else {
        printing.remove(&page);
    }
}
