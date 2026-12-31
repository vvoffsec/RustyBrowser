/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! While the parser of a page waits for a script, this looks for the scripts and style sheets in the
//! part that has already arrived, so that they can load meanwhile.
//!
//! It begins exactly where the parser stopped, and stops itself where the page may change the rules
//! for what comes next. So everything it finds is loaded under the rules that count there.

use std::cell::{Cell, RefCell};

use html5ever::buffer_queue::BufferQueue;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer};
use html5ever::{LocalName, local_name};
use markup5ever::TokenizerResult;

/// Looks through the text that follows a script which the parser waits for.
pub(crate) struct Scanner(Tokenizer<Finds>);

#[derive(Default)]
struct Finds {
    tags: RefCell<Vec<Tag>>,
    /// What comes next may have other rules, so nothing more is looked at.
    has_stopped: Cell<bool>,
    /// How many templates are open. Nothing in them is loaded.
    templates: Cell<usize>,
}

impl Scanner {
    pub(crate) fn new() -> Self {
        Self(Tokenizer::new(Finds::default(), Default::default()))
    }

    /// The scripts and style sheets in the next part of the page.
    pub(crate) fn look_through(&self, text: &BufferQueue) -> Vec<Tag> {
        while !self.has_stopped() && matches!(self.0.feed(text), TokenizerResult::Script(())) {}
        self.0.sink.tags.take()
    }

    pub(crate) fn has_stopped(&self) -> bool {
        self.0.sink.has_stopped.get()
    }
}

impl Finds {
    /// The tokenizer hands back the rest of the text for a script, and nobody reads it then.
    fn stop(&self) -> TokenSinkResult<()> {
        self.has_stopped.set(true);
        TokenSinkResult::Script(())
    }
}

impl TokenSink for Finds {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        let Token::TagToken(tag) = token else {
            return TokenSinkResult::Continue;
        };
        let templates = self.templates.get();
        let is_start = tag.kind == TagKind::StartTag;
        match tag.name {
            local_name!("template") if is_start => self.templates.set(templates + 1),
            local_name!("template") => self.templates.set(templates.saturating_sub(1)),
            local_name!("script") if is_start => {
                if templates == 0 {
                    self.tags.borrow_mut().push(tag);
                }
                return TokenSinkResult::RawData(RawKind::ScriptData);
            },
            local_name!("script") => return TokenSinkResult::Script(()),
            local_name!("link") if is_start && templates == 0 => self.tags.borrow_mut().push(tag),
            // Drawings and formulas are read in another way, also where they end.
            local_name!("base") | local_name!("svg") | local_name!("math") if is_start => {
                return self.stop();
            },
            local_name!("meta") if is_start && sets_rules(&tag) => return self.stop(),
            // The parser takes the content of these for text.
            local_name!("title") | local_name!("textarea") if is_start => {
                return TokenSinkResult::RawData(RawKind::Rcdata);
            },
            local_name!("style") |
            local_name!("xmp") |
            local_name!("iframe") |
            local_name!("noembed") |
            local_name!("noframes") |
            local_name!("noscript")
                if is_start =>
            {
                return TokenSinkResult::RawData(RawKind::Rawtext);
            },
            local_name!("plaintext") if is_start => return TokenSinkResult::Plaintext,
            _ => {},
        }
        TokenSinkResult::Continue
    }
}

/// Whether a `meta` element can have rules for loads. In case of doubt it does.
fn sets_rules(tag: &Tag) -> bool {
    let says = |name, word| {
        attribute(tag, name).is_some_and(|value| value.to_ascii_lowercase().contains(word))
    };
    says(local_name!("http-equiv"), "content-security-policy") ||
        says(local_name!("name"), "referrer")
}

pub(crate) fn attribute(tag: &Tag, name: LocalName) -> Option<&StrTendril> {
    (tag.attrs.iter())
        .find(|attribute| attribute.name.local == name)
        .map(|attribute| &attribute.value)
}
