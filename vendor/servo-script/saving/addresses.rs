/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Finds the addresses in a style sheet.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ops::Range;

use cssparser::{ParseError, Parser, Token, UnicodeRange};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Image,
    Font,
    Style,
}

pub(crate) struct Place {
    /// The whole `url()`, in bytes of the sheet.
    pub(crate) at: Range<usize>,
    pub(crate) address: String,
    /// None if the page doesn't need it.
    pub(crate) kind: Option<Kind>,
}

/// `letters` are all that the page has.
pub(crate) fn find(text: &str, letters: &BTreeSet<u32>) -> Vec<Place> {
    let mut places = Vec::new();
    let reader = Reader {
        letters,
        depth: Cell::new(0),
    };
    reader.read(&mut Parser::new(text), Kind::Image, false, &mut places);
    places
}

/// How many brackets can be inside each other.
const DEEPEST: usize = 100;

struct Reader<'a> {
    letters: &'a BTreeSet<u32>,
    depth: Cell<usize>,
}

impl Reader<'_> {
    /// Finds the addresses in a part of a sheet, where they stand for files of this kind. In
    /// `image-set()`, every text is one.
    fn read(&self, input: &mut Parser, kind: Kind, is_set: bool, places: &mut Vec<Place>) {
        let mut rule = String::new();
        loop {
            let start = input.position().byte_index();
            let Ok(token) = input.next_including_whitespace_and_comments().cloned() else {
                return;
            };
            let address = match token {
                Token::AtKeyword(name) => {
                    rule = name.to_ascii_lowercase();
                    continue;
                }
                Token::Semicolon => {
                    rule.clear();
                    continue;
                }
                Token::UnquotedUrl(address) => address,
                Token::QuotedString(address) if is_set || rule == "import" => address,
                Token::Function(name) if name.eq_ignore_ascii_case("url") => {
                    let address = input.parse_nested_block(|input| {
                        let address = input.expect_string_cloned()?;
                        Ok::<_, ParseError<()>>(address)
                    });
                    match address {
                        Ok(address) => address,
                        Err(_) => continue,
                    }
                }
                Token::CurlyBracketBlock if rule == "font-face" => {
                    self.nested(input, |input| self.read_font(input, places));
                    rule.clear();
                    continue;
                }
                Token::Function(name) => {
                    let is_set = name.to_ascii_lowercase().ends_with("image-set");
                    self.nested(input, |input| self.read(input, kind, is_set, places));
                    continue;
                }
                Token::CurlyBracketBlock => {
                    self.nested(input, |input| self.read(input, kind, false, places));
                    rule.clear();
                    continue;
                }
                Token::ParenthesisBlock | Token::SquareBracketBlock => {
                    self.nested(input, |input| self.read(input, kind, false, places));
                    continue;
                }
                _ => continue,
            };
            let kind = match &*rule {
                "import" => Kind::Style,
                // That is only a name.
                "namespace" => continue,
                _ => kind,
            };
            if kind == Kind::Style {
                // What comes after it are conditions.
                rule.clear();
            }
            // Those point into the page itself, or have all in them already.
            let is_here = address.starts_with('#') || address.starts_with("data:");
            if !is_here {
                places.push(Place {
                    at: start..input.position().byte_index(),
                    address: address.as_ref().to_owned(),
                    kind: Some(kind),
                });
            }
        }
    }

    fn nested(&self, input: &mut Parser, read: impl FnOnce(&mut Parser)) {
        if self.depth.get() == DEEPEST {
            return;
        }
        self.depth.update(|depth| depth + 1);
        let _ = input.parse_nested_block(|input| {
            read(input);
            Ok::<_, ParseError<()>>(())
        });
        self.depth.update(|depth| depth - 1);
    }

    /// A font often comes in several formats and in parts for some letters. Only what the page needs is
    /// loaded.
    fn read_font(&self, input: &mut Parser, places: &mut Vec<Place>) {
        let first = places.len();
        let start = input.state();
        self.read(input, Kind::Font, false, places);
        input.reset(&start);
        let mut ranges = Vec::new();
        while let Ok(token) = input.next() {
            if matches!(token, Token::Ident(name) if name.eq_ignore_ascii_case("unicode-range"))
                && input.expect_colon().is_ok()
            {
                while let Ok(range) = input.try_parse(UnicodeRange::parse) {
                    ranges.push(range);
                    if input.try_parse(|input| input.expect_comma()).is_err() {
                        break;
                    }
                }
            }
        }
        let has_letters = |range: &UnicodeRange| {
            range.start <= range.end && self.letters.range(range.start..=range.end).next().is_some()
        };
        let mut is_needed = ranges.is_empty() || ranges.iter().any(has_letters);
        for place in &mut places[first..] {
            // The format for old versions of Internet Explorer comes first.
            let path = place.address.split(['?', '#']).next();
            if is_needed && !path.is_some_and(|path| path.ends_with(".eot")) {
                is_needed = false;
            } else {
                place.kind = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(text: &str) -> Vec<(&str, String, Option<Kind>)> {
        let found = find(text, &"abc".chars().map(u32::from).collect());
        let found = found.into_iter();
        found
            .map(|it| (&text[it.at], it.address, it.kind))
            .collect()
    }

    #[test]
    fn addresses_in_sheets_are_found() {
        let found = places(
            r#"@import "a.css" screen; @import url(b.css) layer(c); @namespace url(http://w3.org);
            /* url(no.png) */ p::before { content: "url(no.png)"; cursor: url( "d.png" ), auto }
            @media (width > 1px) { q { mask: url(#own), url(data:,x); background:
                image-set("e.png" type("image/png") 1x, url(../f.png) 2x) } }"#,
        );
        let (image, style) = (Some(Kind::Image), Some(Kind::Style));
        assert_eq!(
            found,
            [
                ("\"a.css\"", "a.css".into(), style),
                ("url(b.css)", "b.css".into(), style),
                ("url( \"d.png\" )", "d.png".into(), image),
                ("\"e.png\"", "e.png".into(), image),
                ("url(../f.png)", "../f.png".into(), image),
            ]
        );
    }

    #[test]
    fn many_brackets_are_no_problem() {
        let many = 1_000_000;
        let text = format!("{}{} url(a.png)", "(".repeat(many), ")".repeat(many));
        assert_eq!(places(&text).len(), 1);
    }

    #[test]
    fn only_fonts_that_the_page_needs_are_loaded() {
        let found = places(
            "@font-face { src: url(a.eot); src: url(a.eot?#x), url(a.woff2), url(a.woff) }
            @font-face { src: url(b.woff2); unicode-range: U+0400-04FF, U+63 }
            @font-face { unicode-range: U+4??; src: url(c.woff2) } p { background: url(d.png) }",
        );
        let needed: Vec<_> = found.iter().filter(|it| it.2.is_some()).collect();
        let names: Vec<_> = needed.iter().map(|it| &*it.1).collect();
        assert_eq!(names, ["a.woff2", "b.woff2", "d.png"]);
        assert_eq!(found.len(), 7);
    }
}
