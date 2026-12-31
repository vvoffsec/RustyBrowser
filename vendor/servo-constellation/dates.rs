/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The fields for a date or a time that the person has clicked on. The window shows a calendar there.

use log::warn;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::DateRequest;
use webrender_api::units::DevicePoint;

use crate::questions::Asker;
use crate::slot::Slot;

pub struct Asked {
    pub tab: WebViewId,
    /// The page or frame that the field is in.
    pub page: PipelineId,
    /// The page that the tab showed then.
    pub asker: Asker,
    /// Where the person pressed for this, unless that was a key.
    pub press: Option<DevicePoint>,
    pub request: DateRequest,
    pub answer: Reply,
}

/// Leads back to the field. Without an answer, the field stays as it is.
pub struct Reply(pub(crate) GenericCallback<String>);

impl Asked {
    /// The person can't see where a frame ends, so what it says about its field isn't enough.
    pub fn is_in_frame(&self) -> bool {
        self.page != self.asker.main_page
    }
}

impl Reply {
    /// The date as HTML writes it, or nothing to empty the field.
    pub fn send(self, date: String) {
        if let Err(error) = self.0.send(date) {
            warn!("A date didn't reach its page: {error:?}");
        }
    }
}

pub static ASKED: Slot<Asked> = Slot::new();
