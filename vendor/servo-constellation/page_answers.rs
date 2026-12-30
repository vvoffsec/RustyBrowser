/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Passes answers of the browser on to a page process.
//!
//! The network and storage code never gets a channel of a page process to answer through. The
//! page could close it, which some of that code can't deal with, or stop reading, and then the
//! answer to one page would hold up everyone else. Only the thread of the page's own checkpoint
//! sends to it.

use crossbeam_channel::Sender;
use log::warn;
use profile_traits::generic_callback::GenericCallback as ProfiledCallback;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericCallback, GenericSender, SendError};

use crate::gate::SendAnswer;

/// Waits for the answer of the browser and sends it to the page.
pub(crate) type PassOn = Box<dyn FnOnce()>;

/// How many answers can wait for the thread of the checkpoint.
const MOST_WAITING: usize = 10_000;

pub(crate) const NO_CHANNEL: &str = "there's no channel for the answer";

/// Replaces a channel of the page with one of the checkpoint. This is for questions that the
/// browser answers at once: the thread of the checkpoint waits for the answer.
pub(crate) fn stand_between<T>(page: &mut GenericSender<T>) -> Result<PassOn, &'static str>
where
    T: for<'de> Deserialize<'de> + Serialize + 'static,
{
    let (sender, answer) = generic_channel::channel().ok_or(NO_CHANNEL)?;
    let page = std::mem::replace(page, sender);
    Ok(Box::new(move || {
        if let Ok(answer) = answer.recv() {
            let _ = page.send(answer);
        }
    }))
}

/// Asks the browser something, and waits for the answer.
pub(crate) fn ask<T>(question: impl FnOnce(GenericSender<T>)) -> Option<T>
where
    T: for<'de> Deserialize<'de> + Serialize,
{
    let (sender, answer) = generic_channel::channel()?;
    question(sender);
    answer.recv().ok()
}

/// A channel for answers that can come later, or in parts.
pub(crate) trait Callback: Clone + Sized {
    type Answer: Send + 'static;

    fn passing_on(
        self,
        later: Sender<SendAnswer>,
        look: impl Fn(&Self::Answer) + Clone + Send + 'static,
    ) -> Result<Self, SendError>;
}

macro_rules! callback {
    ($callback:ident) => {
        impl<T> Callback for $callback<T>
        where
            T: for<'de> Deserialize<'de> + Serialize + Send + 'static,
        {
            type Answer = T;

            fn passing_on(
                self,
                later: Sender<SendAnswer>,
                look: impl Fn(&T) + Clone + Send + 'static,
            ) -> Result<Self, SendError> {
                // This runs on a thread that all channels share, so it may not wait for anything.
                Self::new(move |answer| {
                    let Ok(answer) = answer else { return };
                    if later.len() >= MOST_WAITING {
                        return warn!("A page process doesn't read its answers");
                    }
                    let (page, look) = (self.clone(), look.clone());
                    let _ = later.send(Box::new(move || {
                        look(&answer);
                        let _ = page.send(answer);
                    }));
                })
            }
        }
    };
}

callback!(GenericCallback);
callback!(ProfiledCallback);

/// Replaces a channel of the page with one that leads to the thread of the checkpoint.
pub(crate) fn pass_on_later<C: Callback>(
    page: &mut C,
    later: &Sender<SendAnswer>,
) -> Result<(), &'static str> {
    look_and_pass_on(page, later, |_| ())
}

/// The same, but `look` sees each answer before the page gets it.
pub(crate) fn look_and_pass_on<C: Callback>(
    page: &mut C,
    later: &Sender<SendAnswer>,
    look: impl Fn(&C::Answer) + Clone + Send + 'static,
) -> Result<(), &'static str> {
    *page = page
        .clone()
        .passing_on(later.clone(), look)
        .map_err(|_| NO_CHANNEL)?;
    Ok(())
}
