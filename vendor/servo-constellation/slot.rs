/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A place where the constellation leaves something for the window.

use std::sync::{Mutex, OnceLock, PoisonError};

/// Has only the last thing that nobody has taken yet.
pub struct Slot<T> {
    last: Mutex<Option<T>>,
    listener: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl<T> Slot<T> {
    pub(crate) const fn new() -> Self {
        Self {
            last: Mutex::new(None),
            listener: OnceLock::new(),
        }
    }

    /// Calls this from any thread when there is something new. Call it once, before the first tab.
    pub fn listen(&self, listener: impl Fn() + Send + Sync + 'static) {
        let _ = self.listener.set(Box::new(listener));
    }

    pub fn take(&self) -> Option<T> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub(crate) fn put(&self, new: T) {
        let Some(listener) = self.listener.get() else {
            return;
        };
        let before = self
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(new);
        // Not while it's locked, because this can send an answer.
        drop(before);
        listener();
    }

    /// Calls the listener for something that is elsewhere.
    pub(crate) fn call(&self) {
        if let Some(listener) = self.listener.get() {
            listener();
        }
    }
}
