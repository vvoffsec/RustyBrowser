/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The pages that want to make or use a passkey. The window takes them from here and asks the vault.
//! Which website it is comes from the constellation, never from the page.

use std::sync::{Mutex, OnceLock, PoisonError};

use log::warn;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::WebViewId;
use servo_constellation_traits::{PasskeyAnswer, PasskeyRequest};

use crate::questions::Asker;

pub struct Asked {
    pub tab: WebViewId,
    /// The page that the tab showed then.
    pub asker: Asker,
    /// Such as `https://example.com`: the main page of the tab, all frames on the way down, and the
    /// page that asks. They are all the same.
    pub origins: Vec<String>,
    pub request: PasskeyRequest,
    pub answer: Reply,
}

/// Leads back to the page. Without an answer, it says no when it's dropped.
pub struct Reply(Option<GenericCallback<PasskeyAnswer>>);

impl Reply {
    pub(crate) fn new(page: GenericCallback<PasskeyAnswer>) -> Self {
        Self(Some(page))
    }

    pub fn send(mut self, answer: PasskeyAnswer) {
        self.answer(answer);
    }

    fn answer(&mut self, answer: PasskeyAnswer) {
        if let Some(page) = self.0.take()
            && let Err(error) = page.send(answer)
        {
            warn!("The answer about a passkey didn't reach its page: {error:?}");
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.answer(PasskeyAnswer::Refused);
    }
}

/// Only the last one that nobody has taken yet.
static ASKED: Mutex<Option<Asked>> = Mutex::new(None);

static LISTENER: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// Calls this from any thread when a page has asked. Call it once, before the first tab.
pub fn listen(listener: impl Fn() + Send + Sync + 'static) {
    let _ = LISTENER.set(Box::new(listener));
}

pub fn take() -> Option<Asked> {
    ASKED.lock().unwrap_or_else(PoisonError::into_inner).take()
}

pub(crate) fn ask(asked: Asked) {
    let Some(listener) = LISTENER.get() else {
        return;
    };
    let before = ASKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(asked);
    drop(before);
    listener();
}
