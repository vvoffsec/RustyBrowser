/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What's on the clipboard. Servo's messages only have a place for one string.

/// The same text twice, as in other browsers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Clip {
    pub text: String,
    /// With its formatting. Empty if there's none.
    pub html: String,
}

impl Clip {
    /// In bytes. Longer HTML is left out, and the plain text stays. Linux can't hand over much more.
    pub const LONGEST_HTML: usize = 16_000_000;

    pub fn plain(text: String) -> Self {
        let html = String::new();
        Self { text, html }
    }

    /// The length of the text, and then both.
    pub fn to_message(&self) -> String {
        format!("{} {}{}", self.text.len(), self.text, self.html)
    }

    /// A hacked page could say anything here, and then nothing gets copied.
    pub fn from_message(message: &str) -> Option<Self> {
        let (length, both) = message.split_once(' ')?;
        let (text, html) = both.split_at_checked(length.parse().ok()?)?;
        Some(Self {
            text: text.to_owned(),
            html: html.to_owned(),
        })
    }
}
