/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Page loads that turned out to be files. They leave the way to the page here and go to the window
//! instead, which decides whether and where they are saved. The page never gets any of it, and the
//! file still arrives when the page has closed.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, select, unbounded};
use http::header::{CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LENGTH};
use net_traits::{FetchResponseMsg, Metadata};
use servo_base::id::WebViewId;
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::given_loads::ArrivedFile;

/// How many bytes of one file may wait for the disk. The network can't be told to wait.
const MOST_WAITING: usize = 256 * 1024 * 1024;

/// A file that has begun to arrive.
pub struct NewFile {
    pub url: ServoUrl,
    /// The page or frame that wanted it. Nothing if that was the person, without any page.
    pub starter: Option<ImmutableOrigin>,
    /// What the server or the page calls it. It can be anything, also a path or nothing.
    pub name: Option<String>,
    /// How many bytes there will be, if the server says so.
    pub size: Option<u64>,
    /// What it is, as the server says, such as `application/pdf`.
    pub kind: Option<String>,
    /// The tab that it would have been shown in.
    pub tab: Option<WebViewId>,
    /// Whether the person has just chosen this, such as with a click on a link.
    pub was_chosen: bool,
    pub parts: Parts,
    pub stop: Stop,
}

/// Dropping this ends the download.
pub struct Stop(#[expect(dead_code)] Sender<()>);

pub enum Part {
    Bytes(Vec<u8>),
    /// Nothing comes after this.
    End(End),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// All has arrived as the server has sent it.
    Whole,
    Cut,
    /// The server doesn't have it, or doesn't give it away.
    Refused,
}

pub struct Parts {
    parts: Receiver<Part>,
    stopped: Receiver<()>,
    waiting: Arc<AtomicUsize>,
}

impl Parts {
    /// Waits for the next part.
    pub fn next(&self) -> Part {
        let end = Part::End(End::Cut);
        let part = select! {
            recv(self.parts) -> part => part.unwrap_or(end),
            recv(self.stopped) -> _ => end,
        };
        if let Part::Bytes(bytes) = &part {
            self.waiting.fetch_sub(bytes.len(), Ordering::Relaxed);
        }
        part
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.try_recv() == Err(TryRecvError::Disconnected)
    }
}

/// The other end of [`Parts`].
pub struct Feed {
    parts: Sender<Part>,
    waiting: Arc<AtomicUsize>,
}

impl Feed {
    /// Returns false if nobody wants it, or if too much is waiting. Then the file has ended.
    pub fn send(&self, part: Part) -> bool {
        let size = match &part {
            Part::Bytes(bytes) => bytes.len(),
            Part::End(_) => 0,
        };
        if self.waiting.fetch_add(size, Ordering::Relaxed) + size > MOST_WAITING {
            let _ = self.parts.send(Part::End(End::Cut));
            return false;
        }
        self.parts.send(part).is_ok()
    }
}

pub fn channel() -> (Feed, Parts, Stop) {
    let (sender, parts) = unbounded();
    let (stop, stopped) = bounded(0);
    let waiting = Arc::<AtomicUsize>::default();
    let feed = Feed {
        parts: sender,
        waiting: waiting.clone(),
    };
    let parts = Parts {
        parts,
        stopped,
        waiting,
    };
    (feed, parts, Stop(stop))
}

type Listener = Box<dyn Fn(NewFile) + Send + Sync>;

static WINDOW: OnceLock<Listener> = OnceLock::new();

/// Calls this for each new file, on a thread that may not wait. Without it, there are no downloads.
pub fn listen(listener: impl Fn(NewFile) + Send + Sync + 'static) {
    let _ = WINDOW.set(Box::new(listener));
}

/// A file on its way to the window.
pub(crate) struct Saving {
    feed: Feed,
    /// How many bytes are missing, if the server said how many there are.
    missing: Option<u64>,
}

impl Saving {
    /// None if there is nothing to save, or nobody who does it. Without an `answer`, there was an
    /// error.
    pub(crate) fn start(
        answer: Option<&Metadata>,
        tab: Option<WebViewId>,
        file: ArrivedFile,
    ) -> Option<Self> {
        let window = WINDOW.get().filter(|_| file.is_allowed)?;
        let missing = Metadata::default(file.url.clone());
        let is_there = answer.is_some_and(|answer| answer.status.is_success());
        let (saving, new) = Self::new(answer.unwrap_or(&missing), tab, file);
        window(new);
        if is_there {
            return Some(saving);
        }
        saving.feed.send(Part::End(End::Refused));
        None
    }

    fn new(answer: &Metadata, tab: Option<WebViewId>, file: ArrivedFile) -> (Self, NewFile) {
        let headers = answer.headers.as_deref();
        let size = headers
            // It's the size before unpacking.
            .filter(|headers| !headers.contains_key(CONTENT_ENCODING))
            .and_then(|headers| headers.get(CONTENT_LENGTH)?.to_str().ok()?.parse().ok());
        let name = headers
            .and_then(|headers| headers.get(CONTENT_DISPOSITION))
            .and_then(|value| file_name(value.as_bytes()))
            .or(file.name);
        let kind = answer.content_type.as_ref();
        let (feed, parts, stop) = channel();
        let saving = Self {
            feed,
            missing: size,
        };
        let file = NewFile {
            url: answer.final_url.clone(),
            starter: file.starter,
            name,
            size,
            kind: kind.and_then(|kind| Some(kind.0.to_string().split(';').next()?.to_owned())),
            tab,
            was_chosen: file.was_chosen,
            parts,
            stop,
        };
        (saving, file)
    }

    /// Returns false once nobody wants the rest.
    pub(crate) fn next(&mut self, message: &FetchResponseMsg) -> bool {
        match message {
            FetchResponseMsg::ProcessResponseChunk(_, chunk) => {
                let bytes = chunk.to_vec();
                if let Some(missing) = &mut self.missing {
                    // More than there should be is as wrong as less.
                    *missing = missing.checked_sub(bytes.len() as u64).unwrap_or(u64::MAX);
                }
                self.feed.send(Part::Bytes(bytes))
            }
            FetchResponseMsg::ProcessResponseEOF(_, result, _) => {
                let is_whole = result.is_ok() && self.missing.unwrap_or(0) == 0;
                let end = if is_whole { End::Whole } else { End::Cut };
                self.feed.send(Part::End(end));
                true
            }
            _ => true,
        }
    }
}

/// The name in a `Content-Disposition` header: <https://www.rfc-editor.org/rfc/rfc6266>. The one
/// that says how it's written counts more.
fn file_name(header: &[u8]) -> Option<String> {
    let mut plain = None;
    for (name, value) in parameters(header) {
        if name.eq_ignore_ascii_case(b"filename*") {
            let mut parts = value.splitn(3, |byte| *byte == b'\'');
            let charset = parts.next()?;
            let text = percent_decode(parts.nth(1).unwrap_or_default());
            if charset.eq_ignore_ascii_case(b"utf-8")
                && let Ok(text) = String::from_utf8(text)
                && !text.is_empty()
            {
                return Some(text);
            }
        } else if name.eq_ignore_ascii_case(b"filename") && plain.is_none() {
            // Many servers write other letters as UTF-8 here, or like in an address.
            let decoded = String::from_utf8(percent_decode(&value));
            plain = Some(decoded.unwrap_or_else(|_| String::from_utf8_lossy(&value).into_owned()));
        }
    }
    plain.filter(|name| !name.is_empty())
}

/// What comes after the kind, as names and values without their quotes.
fn parameters(header: &[u8]) -> Vec<(&[u8], Vec<u8>)> {
    let mut found = Vec::new();
    let end = |rest: &[u8], byte| rest.iter().position(|other| *other == byte);
    let mut rest = match end(header, b';') {
        Some(kind) => &header[kind + 1..],
        // Some servers leave out the kind.
        None => header,
    };
    while let Some(equals) = end(rest, b'=') {
        // An entry without a value can come first.
        let start = rest[..equals].iter().rposition(|byte| *byte == b';');
        let name = rest[start.map_or(0, |start| start + 1)..equals].trim_ascii();
        rest = rest[equals + 1..].trim_ascii_start();
        let mut value = Vec::new();
        if let Some(quoted) = rest.strip_prefix(b"\"") {
            let mut bytes = quoted.iter();
            while let Some(byte) = bytes.next() {
                match byte {
                    b'"' => break,
                    b'\\' => value.extend(bytes.next()),
                    byte => value.push(*byte),
                }
            }
            rest = bytes.as_slice();
        } else {
            let length = end(rest, b';').unwrap_or(rest.len());
            value.extend(rest[..length].trim_ascii());
            rest = &rest[length..];
        }
        found.push((name, value));
    }
    found
}

pub fn percent_decode(text: &[u8]) -> Vec<u8> {
    let digit = |byte: Option<&u8>| char::from(*byte?).to_digit(16);
    let mut decoded = Vec::with_capacity(text.len());
    let mut at = 0;
    while let Some(byte) = text.get(at) {
        let pair = digit(text.get(at + 1)).zip(digit(text.get(at + 2)));
        if let (b'%', Some((high, low))) = (byte, pair) {
            decoded.push((high * 16 + low) as u8);
            at += 3;
        } else {
            decoded.push(*byte);
            at += 1;
        }
    }
    decoded
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, HeaderValue};
    use hyper_serde::Serde;
    use net_traits::request::RequestId;
    use net_traits::{NetworkError, ResourceFetchTiming, ResourceTimingType};
    use servo_base::id::TEST_WEBVIEW_ID;

    use super::*;

    #[test]
    fn names_are_read_as_servers_write_them() {
        let name = |header: &str| file_name(header.as_bytes());
        let some = |name: &str| Some(name.to_owned());
        assert_eq!(name("attachment; filename=a.txt"), some("a.txt"));
        assert_eq!(
            name("attachment;FileName=\"a; b.txt\";x=y"),
            some("a; b.txt")
        );
        assert_eq!(
            name(r#"attachment; filename="a\"b\\c.txt""#),
            some(r#"a"b\c.txt"#)
        );
        assert_eq!(name("filename=a.txt"), some("a.txt"));
        assert_eq!(
            name("attachment; filename=\"größe.txt\""),
            some("größe.txt")
        );
        assert_eq!(name("attachment; filename=a%20b.txt"), some("a b.txt"));
        assert_eq!(name("attachment; filename=100%.txt"), some("100%.txt"));
        let both = "attachment; filename=\"EURO.txt\"; filename*=UTF-8''%e2%82%ac%20rates.txt";
        assert_eq!(name(both), some("€ rates.txt"));
        assert_eq!(
            name("attachment; filename*=latin9''a.txt; filename=b"),
            some("b")
        );
        for nothing in [
            "attachment",
            "",
            "attachment; filename=",
            "attachment; filename=\"",
            ";=;=",
        ] {
            assert_eq!(name(nothing), None, "{nothing}");
        }
    }

    fn start(headers: &[(&'static str, &'static str)]) -> (Saving, NewFile) {
        let mut answer = Metadata::default(ServoUrl::parse("https://a.example/b").unwrap());
        let headers = headers
            .iter()
            .map(|(name, value)| (name.parse().unwrap(), HeaderValue::from_static(value)));
        answer.headers = Some(Serde(headers.collect::<HeaderMap>()));
        let file = ArrivedFile {
            was_chosen: true,
            is_allowed: true,
            name: None,
            starter: None,
            url: answer.final_url.clone(),
        };
        Saving::new(&answer, Some(TEST_WEBVIEW_ID), file)
    }

    fn chunk(size: usize) -> FetchResponseMsg {
        FetchResponseMsg::ProcessResponseChunk(RequestId::default(), vec![0; size].into())
    }

    fn end(result: Result<(), NetworkError>) -> FetchResponseMsg {
        let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
        FetchResponseMsg::ProcessResponseEOF(RequestId::default(), result, timing)
    }

    fn is_whole(
        headers: &[(&'static str, &'static str)],
        sizes: &[usize],
        result: Result<(), NetworkError>,
    ) -> bool {
        let (mut saving, file) = start(headers);
        for size in sizes {
            assert!(saving.next(&chunk(*size)));
        }
        saving.next(&end(result));
        for size in sizes {
            assert!(matches!(file.parts.next(), Part::Bytes(bytes) if bytes.len() == *size));
        }
        let Part::End(end) = file.parts.next() else {
            panic!("there is more than was sent");
        };
        assert_eq!(saving.feed.waiting.load(Ordering::Relaxed), 0);
        end == End::Whole
    }

    #[test]
    fn only_a_whole_file_counts_as_one() {
        let ten = [("content-length", "10")];
        assert!(is_whole(&ten, &[4, 6], Ok(())));
        assert!(!is_whole(&ten, &[4], Ok(())));
        assert!(!is_whole(&ten, &[4, 7], Ok(())));
        assert!(!is_whole(&ten, &[4, 6], Err(NetworkError::LoadCancelled)));
        assert!(is_whole(&[], &[3], Ok(())));
        let packed = [("content-length", "10"), ("content-encoding", "gzip")];
        assert!(is_whole(&packed, &[100], Ok(())));
    }

    #[test]
    fn a_stopped_file_ends_even_if_nothing_comes() {
        let (_saving, file) = start(&[]);
        assert!(!file.parts.is_stopped());
        drop(file.stop);
        assert!(file.parts.is_stopped());
        assert!(matches!(file.parts.next(), Part::End(End::Cut)));
    }

    #[test]
    fn a_file_that_nobody_wants_or_can_store_ends() {
        let (mut saving, file) = start(&[]);
        assert!(saving.next(&chunk(1)));
        drop(file);
        assert!(!saving.next(&chunk(1)));

        let (mut saving, file) = start(&[]);
        assert!(saving.next(&chunk(MOST_WAITING)));
        assert!(!saving.next(&chunk(1)));
        assert!(matches!(file.parts.next(), Part::Bytes(_)));
        assert!(matches!(file.parts.next(), Part::End(End::Cut)));
    }
}
