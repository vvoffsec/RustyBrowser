/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Keeps answers of other sites that only make sense as data (HTML, JSON, XML and text) out of a
//! page process. A page can ask any site for an image or a script, with the person's cookies, and
//! the bytes of the answer end up in its process even though its scripts can't read them.
//!
//! This follows Chrome's Cross-Origin Read Blocking: the declared type counts only if the first
//! bytes agree with it, because many servers send scripts and images with the wrong type.

use http::header::{CONTENT_TYPE, HeaderMap, SET_COOKIE, X_CONTENT_TYPE_OPTIONS};
use net_traits::request::{Destination, RequestId};
use net_traits::{FetchMetadata, FetchResponseMsg, FilteredMetadata, Metadata, NetworkError};
use servo_url::ServoUrl;

use crate::site::Site;

/// How much of an answer is looked at before deciding.
const SAMPLE_SIZE: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Declared {
    Markup,
    Json,
    /// Plain text, or no type at all.
    Unclear,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Private,
    Fine,
    NeedMore,
}

enum State {
    Waiting,
    /// Messages are held back until there are enough bytes to decide.
    Undecided {
        declared: Declared,
        sample: Vec<u8>,
        held: Vec<FetchResponseMsg>,
    },
    Open,
    Blocked,
}

/// Looks at the answer to one request that did not ask for permission to read it.
pub(crate) struct AnswerFilter {
    /// The site that the process belongs to.
    site: Site,
    request_url: ServoUrl,
    destination: Destination,
    state: State,
}

impl AnswerFilter {
    pub(crate) fn new(site: Site, request_url: ServoUrl, destination: Destination) -> Self {
        Self {
            site,
            request_url,
            destination,
            state: State::Waiting,
        }
    }

    /// Takes the next message of the answer, and returns the ones that the page may have now.
    pub(crate) fn next(&mut self, message: FetchResponseMsg) -> Vec<FetchResponseMsg> {
        match &mut self.state {
            State::Open => vec![message],
            State::Waiting => match message {
                FetchResponseMsg::ProcessResponse(id, Ok(metadata)) => self.start(id, metadata),
                FetchResponseMsg::ProcessContentLength(..) => vec![],
                message => vec![message],
            },
            State::Undecided {
                declared,
                sample,
                held,
            } => {
                let at_end = matches!(message, FetchResponseMsg::ProcessResponseEOF(..));
                if let FetchResponseMsg::ProcessResponseChunk(_, chunk) = &message {
                    let wanted = SAMPLE_SIZE.saturating_sub(sample.len()).min(chunk.len());
                    sample.extend_from_slice(&chunk[..wanted]);
                }
                let id = message.request_id();
                held.push(message);
                match judge(*declared, sample, at_end || sample.len() >= SAMPLE_SIZE) {
                    Verdict::NeedMore => vec![],
                    Verdict::Fine => {
                        let held = std::mem::take(held);
                        self.state = State::Open;
                        held
                    }
                    Verdict::Private => {
                        let end = held.pop().filter(|_| at_end);
                        let mut messages = self.block(id);
                        messages.extend(end.and_then(|message| self.blocked(message)));
                        messages
                    }
                }
            }
            State::Blocked => self.blocked(message).into_iter().collect(),
        }
    }

    fn start(&mut self, id: RequestId, mut metadata: FetchMetadata) -> Vec<FetchResponseMsg> {
        let answer = match &mut metadata {
            FetchMetadata::Unfiltered(answer) => answer,
            FetchMetadata::Filtered { unsafe_, .. } => unsafe_,
        };
        let from_other_site = matches!(answer.final_url.scheme(), "http" | "https")
            && !self.site.may_use_data_of(&answer.final_url);
        if !from_other_site {
            self.state = State::Open;
            return vec![FetchResponseMsg::ProcessResponse(id, Ok(metadata))];
        }

        let mut no_headers = HeaderMap::new();
        let headers = match &mut answer.headers {
            Some(headers) => &mut headers.0,
            None => &mut no_headers,
        };
        // Cookies that scripts can't read must not reach the process this way either.
        headers.remove(SET_COOKIE);

        // Where another site sends people can hold a secret, such as a sign-in code.
        if answer.status.in_range(300..=399) {
            return self.block(id);
        }

        match declared_type(headers, answer.status.in_range(206..=206)) {
            Some(Ok(declared)) => {
                self.state = State::Undecided {
                    declared,
                    sample: vec![],
                    held: vec![FetchResponseMsg::ProcessResponse(id, Ok(metadata))],
                };
                vec![]
            }
            Some(Err(Private)) => self.block(id),
            None => {
                self.state = State::Open;
                vec![FetchResponseMsg::ProcessResponse(id, Ok(metadata))]
            }
        }
    }

    /// Whether the request came from a script, which must not see that the answer was blocked.
    fn asked_by_script(&self) -> bool {
        self.destination == Destination::None
    }

    fn block(&mut self, id: RequestId) -> Vec<FetchResponseMsg> {
        self.state = State::Blocked;
        let answer = if self.asked_by_script() {
            Ok(FetchMetadata::Filtered {
                filtered: FilteredMetadata::Opaque,
                unsafe_: Metadata::default(self.request_url.clone()),
            })
        } else {
            Err(NetworkError::CrossOriginResponse)
        };
        vec![FetchResponseMsg::ProcessResponse(id, answer)]
    }

    fn blocked(&self, message: FetchResponseMsg) -> Option<FetchResponseMsg> {
        match message {
            FetchResponseMsg::ProcessResponseEOF(id, result, timing) => {
                let result = if self.asked_by_script() {
                    result
                } else {
                    Err(NetworkError::CrossOriginResponse)
                };
                Some(FetchResponseMsg::ProcessResponseEOF(id, result, timing))
            }
            _ => None,
        }
    }
}

struct Private;

/// What the server says it sends: None if a page may use it, such as an image or a script, an
/// error if it's certainly private, and otherwise what to look for in the first bytes.
fn declared_type(headers: &HeaderMap, partial: bool) -> Option<Result<Declared, Private>> {
    let header = |name| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    };
    let essence = header(CONTENT_TYPE)
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    let declared = match essence.as_str() {
        "image/svg+xml" => return None,
        "text/html" | "text/xml" | "application/xml" => Declared::Markup,
        "application/json" | "text/json" => Declared::Json,
        "text/plain" | "" => Declared::Unclear,
        "application/gzip"
        | "application/msword"
        | "application/pdf"
        | "application/x-protobuf"
        | "application/zip"
        | "multipart/byteranges"
        | "text/csv"
        | "text/event-stream" => return Some(Err(Private)),
        essence if essence.ends_with("+xml") => Declared::Markup,
        essence if essence.ends_with("+json") => Declared::Json,
        essence if essence.starts_with("application/vnd.openxmlformats-officedocument") => {
            return Some(Err(Private));
        }
        _ => return None,
    };

    let type_is_certain = !essence.is_empty()
        && header(X_CONTENT_TYPE_OPTIONS)
            .split(',')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("nosniff"));
    // The first bytes of a part of a file say nothing about the file.
    if type_is_certain || (partial && !essence.is_empty()) {
        return Some(Err(Private));
    }
    Some(Ok(declared))
}

fn judge(declared: Declared, sample: &[u8], is_all: bool) -> Verdict {
    // UTF-16 text has zeros between the letters of the markup that this looks for.
    let without_zeros;
    let sample = match sample {
        [0xef, 0xbb, 0xbf, rest @ ..] => rest,
        [0xfe, 0xff, rest @ ..] | [0xff, 0xfe, rest @ ..] => {
            without_zeros = rest
                .iter()
                .copied()
                .filter(|byte| *byte != 0)
                .collect::<Vec<_>>();
            &without_zeros[..]
        }
        sample => sample,
    };

    let mut unsure = false;
    for check in [
        // Put in front of private JSON so that it can't be used as a script.
        Some(starts_with_script_breaker(sample)),
        (declared != Declared::Json).then(|| looks_like_markup(sample)),
        Some(looks_like_json(sample, declared)),
    ]
    .into_iter()
    .flatten()
    {
        match check {
            Verdict::Private => return Verdict::Private,
            Verdict::NeedMore => unsure = true,
            Verdict::Fine => {}
        }
    }
    if unsure && !is_all {
        Verdict::NeedMore
    } else {
        Verdict::Fine
    }
}

fn starts_with_script_breaker(sample: &[u8]) -> Verdict {
    let mut verdict = Verdict::Fine;
    for breaker in [
        &b")]}'"[..],
        b"{}&&",
        b"{} &&",
        b"for(;;);",
        b"for (;;);",
        b"while(1);",
        b"while (1);",
    ] {
        if sample.starts_with(breaker) {
            return Verdict::Private;
        }
        if breaker.starts_with(sample) {
            verdict = Verdict::NeedMore;
        }
    }
    verdict
}

fn looks_like_markup(sample: &[u8]) -> Verdict {
    let mut rest = sample.trim_ascii_start();
    // A script may start with an HTML comment too, so look at what comes after it.
    while let Some(comment) = rest.strip_prefix(b"<!--") {
        let Some(end) = comment.windows(3).position(|bytes| bytes == b"-->") else {
            return Verdict::NeedMore;
        };
        rest = comment[end + 3..].trim_ascii_start();
    }
    match rest {
        [] | [b'<'] => Verdict::NeedMore,
        [b'<', b'?', ..] => Verdict::Private,
        [b'<', b'!', name @ ..] => match name {
            [] | [b'-'] => Verdict::NeedMore,
            [first, ..] if first.is_ascii_alphabetic() => Verdict::Private,
            _ => Verdict::Fine,
        },
        [b'<', first, ..] if first.is_ascii_alphabetic() => Verdict::Private,
        _ => Verdict::Fine,
    }
}

fn looks_like_json(sample: &[u8], declared: Declared) -> Verdict {
    let sample = sample.trim_ascii_start();
    // A server that says it's JSON needs only a first letter that agrees. A script that is called
    // from JSON's type by mistake starts with a name.
    if declared == Declared::Json {
        return match sample {
            [] => Verdict::NeedMore,
            [b'{' | b'[' | b'"' | b'-' | b'0'..=b'9', ..] => Verdict::Private,
            _ if [&b"true"[..], b"false", b"null"].contains(&sample.trim_ascii_end()) => {
                Verdict::Private
            }
            _ if [&b"true"[..], b"false", b"null"]
                .iter()
                .any(|word| word.starts_with(sample)) =>
            {
                Verdict::NeedMore
            }
            _ => Verdict::Fine,
        };
    }

    // Otherwise it has to start with an object's first name, which no script does.
    let Some(rest) = sample.strip_prefix(b"{") else {
        return if sample.is_empty() {
            Verdict::NeedMore
        } else {
            Verdict::Fine
        };
    };
    let rest = rest.trim_ascii_start();
    let Some(name) = rest.strip_prefix(b"\"") else {
        return if rest.is_empty() {
            Verdict::NeedMore
        } else {
            Verdict::Fine
        };
    };
    let mut escaped = false;
    for (index, byte) in name.iter().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => {
                return match name[index + 1..].trim_ascii_start() {
                    [] => Verdict::NeedMore,
                    [b':', ..] => Verdict::Private,
                    _ => Verdict::Fine,
                };
            }
            _ => {}
        }
    }
    Verdict::NeedMore
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http::HeaderValue;
    use net_traits::http_status::HttpStatus;
    use net_traits::{ResourceFetchTiming, ResourceTimingType};

    use super::*;

    fn url(address: &str) -> ServoUrl {
        ServoUrl::parse(address).expect("test address")
    }

    /// Sends an answer of another site through the filter, and returns the bytes that arrive, or
    /// None if the page gets an error.
    fn receive(
        content_type: &str,
        nosniff: bool,
        body: &[&[u8]],
        destination: Destination,
    ) -> Option<Vec<u8>> {
        let id = RequestId::default();
        let mut metadata = Metadata::default(url("http://192.0.2.2/answer"));
        let mut headers = HeaderMap::new();
        headers.insert(SET_COOKIE, HeaderValue::from_static("secret=1; HttpOnly"));
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(content_type).expect("test type"),
        );
        if nosniff {
            headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        }
        metadata.headers = Some(hyper_serde::Serde(headers));
        metadata.status = HttpStatus::default();

        let mut messages = vec![FetchResponseMsg::ProcessResponse(
            id,
            Ok(FetchMetadata::Filtered {
                filtered: FilteredMetadata::Opaque,
                unsafe_: metadata,
            }),
        )];
        messages.extend(body.iter().map(|chunk| {
            FetchResponseMsg::ProcessResponseChunk(id, Bytes::copy_from_slice(chunk))
        }));
        messages.push(FetchResponseMsg::ProcessResponseEOF(
            id,
            Ok(()),
            ResourceFetchTiming::new(ResourceTimingType::Resource),
        ));

        let mut filter = AnswerFilter::new(
            Site::for_origin(&url("http://192.0.2.1/").origin()),
            url("http://192.0.2.2/answer"),
            destination,
        );
        let mut bytes = vec![];
        let mut ended = false;
        let mut failed = false;
        for message in messages
            .into_iter()
            .flat_map(|message| filter.next(message))
        {
            match message {
                FetchResponseMsg::ProcessResponse(_, Ok(metadata)) => assert!(
                    metadata
                        .metadata()
                        .headers
                        .as_ref()
                        .is_none_or(|headers| !headers.contains_key(SET_COOKIE))
                ),
                FetchResponseMsg::ProcessResponse(_, Err(_)) => failed = true,
                FetchResponseMsg::ProcessResponseChunk(_, chunk) => bytes.extend(chunk),
                FetchResponseMsg::ProcessResponseEOF(..) => ended = true,
                _ => {}
            }
        }
        assert!(ended, "every answer has an end");
        (!failed).then_some(bytes)
    }

    #[test]
    fn data_of_other_sites_is_blocked() {
        for (content_type, body) in [
            ("text/html", &b"<!doctype html><p>Your balance"[..]),
            (
                "text/html; charset=utf-8",
                b"\xef\xbb\xbf  <!-- hi --> <HTML>",
            ),
            ("text/html", b"\xff\xfe<\0h\0t\0m\0l\0>\0"),
            ("application/json", b"[1, 2, 3]"),
            ("application/json", b"true"),
            ("application/problem+json", b" {\"a\": 1}"),
            ("text/plain", b"{ \"a\\\"b\" : 1}"),
            ("text/html", b"{\"a\": 1}"),
            ("text/plain", b")]}'\n[1]"),
            ("application/xml", b"<?xml version='1.0'?><a/>"),
            ("application/pdf", b"%PDF"),
        ] {
            let image = receive(content_type, false, &[body], Destination::Image);
            assert_eq!(image, None, "{content_type} as an image");
            let script = receive(content_type, false, &[body], Destination::None);
            assert_eq!(script, Some(vec![]), "{content_type} for a script");
        }
    }

    #[test]
    fn data_that_arrives_in_pieces_is_blocked() {
        let pieces = [&b" "[..], b"<!-", b"- x --", b"> <", b"p>secret"];
        assert_eq!(
            receive("text/html", false, &pieces, Destination::Image),
            None
        );
        let pieces = [&b"{"[..], b" \"na", b"me\" ", b": 1}"];
        assert_eq!(
            receive("text/plain", false, &pieces, Destination::Image),
            None
        );
    }

    #[test]
    fn images_and_scripts_still_arrive() {
        for (content_type, body) in [
            ("image/png", &b"\x89PNG"[..]),
            (
                "image/svg+xml",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            ),
            ("text/javascript", b"{\"a\": 1}"),
            ("text/css", b"p { color: red }"),
            // Sent with the wrong type, as many servers do.
            ("text/html", b"window.x = 1;"),
            ("text/html", b"<!-- old script\nwindow.x = 1;"),
            ("text/html", b"\xff\xd8\xff\xe0 a photo"),
            ("text/plain", b"var a = {\"b\": 1};"),
            ("text/plain", b"{ let a = 1; }"),
            ("application/json", b"callback({\"a\": 1})"),
            ("", b"window.x = 1;"),
            ("text/html", b""),
        ] {
            assert_eq!(
                receive(content_type, false, &[body], Destination::Script).as_deref(),
                Some(body),
                "{content_type}"
            );
        }
        let long = vec![b' '; 3000];
        assert_eq!(
            receive("text/html", false, &[&long, b"x"], Destination::Script).map(|b| b.len()),
            Some(3001)
        );
    }

    #[test]
    fn a_server_can_insist_on_its_type() {
        let script = b"window.x = 1;";
        for content_type in ["text/html", "text/plain", "application/json"] {
            assert_eq!(
                receive(content_type, true, &[script], Destination::Image),
                None
            );
        }
        assert!(receive("text/javascript", true, &[script], Destination::Script).is_some());
    }
}
