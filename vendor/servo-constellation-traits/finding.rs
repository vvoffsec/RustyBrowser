/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! How the window and the browser process ask pages for words that the person looks for. They send it
//! in place of a script, because the scripts of a page could see what one does.

use serde::{Deserialize, Serialize};
use servo_base::id::BrowsingContextId;

const FIND: &str = "find:";

/// Where to go among the places with the words.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum Step {
    /// Nowhere. The places are only marked.
    Stay,
    /// To the first from the current one, or from what is in view.
    Here,
    Next,
    Back,
    First,
    Last,
}

/// Left, top, right and bottom, in the view of a page.
pub type Place = [f32; 4];

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub enum Find {
    /// Without words, the marks go.
    Words(String, Step),
    /// Moves to this place in a frame of the page.
    Frame(BrowsingContextId, Place),
}

impl Find {
    pub fn script(&self) -> String {
        FIND.to_owned() + &serde_json::to_string(self).expect("this can always be written")
    }

    pub fn read(script: &str) -> Option<Self> {
        serde_json::from_str(script.strip_prefix(FIND)?).ok()
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Found {
    /// Of the current one, from 1. Zero if there is none any more in the direction of the step.
    pub number: u32,
    pub count: u32,
    /// Where the page has moved to.
    pub place: Option<Place>,
    /// The frames in the page that nobody can see.
    pub hidden: Vec<BrowsingContextId>,
}

impl Found {
    pub fn text(&self) -> String {
        serde_json::to_string(self).expect("this can always be written")
    }

    pub fn read(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }
}
