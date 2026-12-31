/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Keeps answers of other sites that only make sense as data (HTML, JSON, XML and text) out of a
//! page process. A page can ask any site for an image or a script, with the person's cookies, and
//! the bytes of the answer end up in its process even though its scripts can't read them.
//!
//! This follows Chrome's Opaque Response Blocking: the declared type counts only if the first
//! bytes agree with it, because many servers send scripts and images with the wrong type.
//!
//! It also takes out of every answer the headers that aren't for the page.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use http::header::{
    CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderMap,
    HeaderName, HeaderValue, LINK, REFERRER_POLICY, REFRESH, SET_COOKIE, TRANSFER_ENCODING,
    X_CONTENT_TYPE_OPTIONS,
};
use mime::Mime;
use net_traits::fetch::headers::{
    determine_nosniff, extract_mime_type_as_dataurl_mime, extract_mime_type_as_mime,
    get_decode_and_split_header_name,
};
use net_traits::http_status::HttpStatus;
use net_traits::mime_classifier::{ApacheBugFlag, MediaType, MimeClassifier, NoSniffFlag};
use net_traits::request::{Destination, RequestId, RequestMode};
use net_traits::{
    FetchMetadata, FetchResponseMsg, FilteredMetadata, LoadContext, Metadata, NetworkError,
};
use servo_url::ServoUrl;

use crate::site::Site;

/// How much of an answer is looked at before deciding. Usually the first bytes are enough, but a
/// page can start with a long comment.
const SAMPLE_SIZE: usize = 16 * 1024;

/// What the page code reads from answers that its scripts can't read.
const NEEDED_HEADERS: [HeaderName; 5] = [
    CONTENT_LENGTH,
    CONTENT_RANGE,
    CONTENT_TYPE,
    REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
];

/// The files that turned out to be sound or video, so that the player can skip to a later part.
#[derive(Clone, Default)]
pub(crate) struct KnownMedia(Arc<Mutex<VecDeque<ServoUrl>>>);

impl KnownMedia {
    const MOST: usize = 100;

    fn add(&self, url: ServoUrl) {
        let mut urls = self.0.lock().unwrap();
        if !urls.contains(&url) {
            urls.truncate(Self::MOST - 1);
            urls.push_front(url);
        }
    }

    fn contains(&self, url: &ServoUrl) -> bool {
        self.0.lock().unwrap().contains(url)
    }
}

/// What a server says it sends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Declared {
    /// Something that pages can use from other sites, such as an image or a script.
    ForPages,
    Markup,
    Json,
    /// Plain text, a type that says too little, or no type at all.
    Unclear,
    /// Data that no page can use from another site.
    Private,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Private,
    Fine,
    NeedMore,
}

enum State {
    Waiting,
    /// The answer is held back until there are enough bytes to decide.
    Undecided {
        metadata: Box<FetchMetadata>,
        declared: Declared,
        /// Whether this is only a part of the file.
        partial: bool,
        length: Option<usize>,
        body: Vec<u8>,
        /// How much there has to be before looking again, so that many small pieces don't cost
        /// much time.
        look_at: usize,
    },
    Open,
    Blocked,
}

/// Looks at the answer to one request.
pub(crate) struct AnswerFilter {
    /// The site that the process belongs to.
    site: Site,
    request_url: ServoUrl,
    destination: Destination,
    mode: RequestMode,
    known_media: KnownMedia,
    was_cut_off: bool,
    /// The page only wants to have it saved.
    is_download: bool,
    /// The person wants to read the markup.
    shows_source: bool,
    state: State,
}

impl AnswerFilter {
    pub(crate) fn new(
        site: Site,
        request_url: ServoUrl,
        destination: Destination,
        mode: &RequestMode,
        known_media: KnownMedia,
    ) -> Self {
        Self {
            site,
            request_url,
            destination,
            mode: mode.clone(),
            known_media,
            was_cut_off: false,
            is_download: false,
            shows_source: false,
            state: State::Waiting,
        }
    }

    /// The process wants no more of this answer, so its end won't be the real one.
    pub(crate) fn cut_off(&mut self) {
        self.was_cut_off = true;
    }

    /// This has turned out to be a file. `is_wanted` says that the page asked for one, so that not
    /// even an error takes its place.
    pub(crate) fn keep_file(&mut self, is_wanted: bool) {
        self.is_download = is_wanted;
    }

    /// The page load becomes a text, in which nothing runs.
    pub(crate) fn show_source(&mut self) {
        self.shows_source = true;
    }

    pub(crate) fn is_blocked(&self) -> bool {
        matches!(self.state, State::Blocked)
    }

    /// Takes the next message of the answer, and returns the ones that the page may have now.
    pub(crate) fn next(&mut self, message: FetchResponseMsg) -> Vec<FetchResponseMsg> {
        match &mut self.state {
            State::Open => vec![message],
            State::Waiting => match message {
                FetchResponseMsg::ProcessResponse(id, _) if self.is_download => {
                    self.state = State::Blocked;
                    let mut answer = Metadata::default(self.request_url.clone());
                    // This status keeps the page that is there.
                    answer.status = http::StatusCode::NO_CONTENT.into();
                    let answer = Ok(FetchMetadata::Unfiltered(answer));
                    vec![FetchResponseMsg::ProcessResponse(id, answer)]
                }
                FetchResponseMsg::ProcessResponse(id, Ok(metadata)) => self.start(id, metadata),
                // The network code has refused the answer, so nobody gets its body.
                FetchResponseMsg::ProcessResponseChunk(..) => vec![],
                message => vec![message],
            },
            State::Undecided { length, body, .. } => match message {
                FetchResponseMsg::ProcessResponseChunk(id, chunk) => {
                    body.extend_from_slice(&chunk);
                    self.look(id, false)
                }
                FetchResponseMsg::ProcessResponseEOF(id, ..) => {
                    let mut messages = self.look(id, true);
                    messages.extend(self.next(message));
                    messages
                }
                FetchResponseMsg::ProcessContentLength(_, size) => {
                    *length = Some(size);
                    vec![]
                }
                message => vec![message],
            },
            State::Blocked => self.blocked(message).into_iter().collect(),
        }
    }

    fn start(&mut self, id: RequestId, mut metadata: FetchMetadata) -> Vec<FetchResponseMsg> {
        remove_cookies(&mut metadata);
        let url = &metadata.metadata().final_url;
        let from_other_site =
            matches!(url.scheme(), "http" | "https") && !self.site.may_use_data_of(url);
        // Only `NoCors` doesn't ask the other site for permission to read the answer. Page loads
        // need everything, and the checkpoint only lets them go to the process's own site.
        if from_other_site && !matches!(self.mode, RequestMode::NoCors | RequestMode::Navigate) {
            remove_hidden(&mut metadata);
        }
        if self.mode == RequestMode::Navigate {
            let answer = whole(&mut metadata);
            if is_file(answer) {
                self.state = State::Blocked;
                *answer = Metadata::default(answer.final_url.clone());
                // As above.
                answer.status = http::StatusCode::NO_CONTENT.into();
                return vec![FetchResponseMsg::ProcessResponse(id, Ok(metadata))];
            }
            clean_type(answer);
            if self.shows_source {
                make_text(answer);
            }
        }
        if !from_other_site || self.mode != RequestMode::NoCors {
            self.state = State::Open;
            return vec![FetchResponseMsg::ProcessResponse(id, Ok(metadata))];
        }

        let answer = metadata.metadata();
        let no_headers = HeaderMap::new();
        let headers = answer
            .headers
            .as_ref()
            .map_or(&no_headers, |headers| &headers.0);
        // Where another site sends people can hold a secret, such as a sign-in code.
        if answer.status.in_range(300..=399) || is_only_for_its_site(headers) {
            return self.block(id);
        }
        // Read as a style sheet, nearly any text gives something that the page can see.
        if self.destination == Destination::Style
            && !extract_mime_type_as_mime(headers)
                .is_some_and(|type_| MimeClassifier::is_css(&type_))
        {
            return self.block(id);
        }
        let partial = answer.status.in_range(206..=206);
        let mut declared = declared_type(headers);
        // The first bytes of a later part of a file say nothing about the file.
        if declared == Declared::Unclear && partial && !starts_at_the_beginning(headers) {
            declared = if self.known_media.contains(&answer.final_url) {
                Declared::ForPages
            } else {
                Declared::Private
            };
        }
        let is_blocked = match declared {
            Declared::ForPages => false,
            Declared::Private => true,
            Declared::Unclear => !is_readable(headers),
            Declared::Markup | Declared::Json => {
                !is_readable(headers) || partial && !starts_at_the_beginning(headers)
            }
        };
        if is_blocked {
            return self.block(id);
        }

        remove_hidden(&mut metadata);
        self.state = State::Undecided {
            metadata: Box::new(metadata),
            declared,
            partial,
            length: None,
            body: vec![],
            look_at: 1,
        };
        vec![]
    }

    /// Decides if there is enough to do so.
    fn look(&mut self, id: RequestId, at_end: bool) -> Vec<FetchResponseMsg> {
        let State::Undecided {
            metadata,
            declared,
            partial,
            length,
            body,
            look_at,
        } = &mut self.state
        else {
            return vec![];
        };
        if body.is_empty() {
            return if at_end { self.empty(id) } else { vec![] };
        }
        if !at_end && body.len() < *look_at {
            return vec![];
        }
        let sample = &body[..body.len().min(SAMPLE_SIZE)];
        let is_all = at_end || sample.len() == SAMPLE_SIZE;
        match judge(*declared, sample, is_all) {
            Verdict::NeedMore if !is_all => {
                *look_at = match body.len() {
                    ..1024 => body.len() + 1,
                    length => (length * 2).min(SAMPLE_SIZE),
                };
                return vec![];
            }
            // The rest could still have told what it is.
            Verdict::NeedMore if at_end && (*partial || self.was_cut_off) => return self.block(id),
            Verdict::Private => return self.block(id),
            Verdict::NeedMore | Verdict::Fine => {}
        }

        if *declared == Declared::Unclear
            && matches!(self.destination, Destination::Audio | Destination::Video)
            && is_media(sample)
        {
            self.known_media.add(metadata.metadata().final_url.clone());
        }
        let metadata = metadata.clone();
        let length = length.map(|size| FetchResponseMsg::ProcessContentLength(id, size));
        let body = std::mem::take(body).into();
        self.state = State::Open;
        [FetchResponseMsg::ProcessResponse(id, Ok(*metadata))]
            .into_iter()
            .chain(length)
            .chain([FetchResponseMsg::ProcessResponseChunk(id, body)])
            .collect()
    }

    /// Whether the request came from a script, which must not see that the answer was blocked.
    fn asked_by_script(&self) -> bool {
        self.destination == Destination::None
    }

    /// An answer that says nothing about what the other site sent.
    fn plain(&self, id: RequestId, status: HttpStatus) -> FetchResponseMsg {
        let mut unsafe_ = Metadata::default(self.request_url.clone());
        unsafe_.status = status;
        FetchResponseMsg::ProcessResponse(
            id,
            Ok(FetchMetadata::Filtered {
                filtered: FilteredMetadata::Opaque,
                unsafe_,
            }),
        )
    }

    /// An answer without a body can't be looked at. Scripts of the page may notice whether it
    /// loaded, but nothing else.
    fn empty(&mut self, id: RequestId) -> Vec<FetchResponseMsg> {
        let State::Undecided { metadata, .. } = &self.state else {
            return vec![];
        };
        let status = if metadata.metadata().status.is_success() {
            HttpStatus::default()
        } else {
            http::StatusCode::NOT_FOUND.into()
        };
        self.state = State::Open;
        vec![self.plain(id, status)]
    }

    fn block(&mut self, id: RequestId) -> Vec<FetchResponseMsg> {
        self.state = State::Blocked;
        vec![if self.asked_by_script() {
            self.plain(id, HttpStatus::default())
        } else {
            FetchResponseMsg::ProcessResponse(id, Err(NetworkError::CrossOriginResponse))
        }]
    }

    fn blocked(&self, message: FetchResponseMsg) -> Option<FetchResponseMsg> {
        match message {
            FetchResponseMsg::ProcessResponseEOF(id, result, timing) => {
                let result = if self.asked_by_script() || self.mode == RequestMode::Navigate {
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

/// Everything about an answer. What scripts may see of it is in another field, which the network
/// code has already cleaned.
fn whole(metadata: &mut FetchMetadata) -> &mut Metadata {
    match metadata {
        FetchMetadata::Unfiltered(answer) => answer,
        FetchMetadata::Filtered { unsafe_, .. } => unsafe_,
    }
}

/// Scripts can't read cookies that are only for servers, so they must not reach the process this
/// way either. The network code has already stored them.
fn remove_cookies(metadata: &mut FetchMetadata) {
    if let Some(headers) = &mut whole(metadata).headers {
        headers.0.remove(SET_COOKIE);
        headers.0.remove("set-cookie2");
    }
}

/// Whether the server says that people should save this instead of opening it. Sites do that with
/// files from other people, which must not run as a page of the site.
fn is_download(answer: &Metadata) -> bool {
    let is_redirect = matches!(answer.status.raw_code(), 301 | 302 | 303 | 307 | 308);
    let Some(headers) = &answer.headers else {
        return false;
    };
    let mut values = headers.0.get_all(CONTENT_DISPOSITION).iter();
    !(is_redirect && answer.location_url.is_some())
        && values.any(|value| {
            let kind = value.as_bytes().split(|byte| *byte == b';').next();
            let kind = kind.unwrap_or_default().trim_ascii();
            // Other kinds than `inline` mean the same as `attachment`. Some servers leave it out.
            !kind.is_empty() && !kind.contains(&b'=') && !kind.eq_ignore_ascii_case(b"inline")
        })
}

/// Servo's page code guesses that something is a page if there's no clear type. It may not do that
/// if the server gives a type that can't be read, nor with `nosniff`, which asks not to guess.
/// It never takes text for a page.
fn clean_type(answer: &mut Metadata) {
    let headers = answer.headers.as_deref().cloned().unwrap_or_default();
    let nosniff = determine_nosniff(&headers);
    if answer.content_type.is_none() {
        let declared = mime_type(&headers).or_else(|| start_of_type(&headers));
        answer.set_content_type(declared.as_ref());
    }
    // The page code would run the scripts in every kind of XML, but sites only expect that from
    // these. It shows the pictures as pictures.
    let is_data = answer.content_type.clone().is_some_and(|content_type| {
        let kind = Mime::from(content_type.0);
        kind.suffix() == Some(mime::XML)
            && !["application/xhtml+xml", "image/svg+xml"].contains(&kind.essence_str())
    });
    if is_data {
        answer.set_content_type(Some(&mime::TEXT_PLAIN_UTF_8));
    }
    let is_unknown = answer.content_type.as_ref().is_none_or(|content_type| {
        let name = content_type.0.to_string();
        let name = name.split(';').next().unwrap_or_default().trim();
        ["unknown/unknown", "application/unknown", "*/*"].contains(&name)
    });
    if nosniff && is_unknown {
        answer.set_content_type("text/plain".parse().ok().as_ref());
    }
}

/// Turns a page into the text that it's written in. Pictures and other files stay what they are.
fn make_text(answer: &mut Metadata) {
    let kind = answer.content_type.clone().map(|kind| Mime::from(kind.0));
    let is_text = kind.as_ref().is_none_or(|kind| {
        kind.type_() == mime::TEXT
            || [Some(mime::XML), Some(mime::JSON)].contains(&kind.suffix())
            || [mime::XML, mime::JSON, mime::JAVASCRIPT].contains(&kind.subtype())
    });
    if !is_text {
        return;
    }
    // Most pages that don't say this here say so in their markup, which nobody reads now.
    let charset = kind.as_ref().and_then(|kind| kind.get_param(mime::CHARSET));
    let charset = charset.map_or("utf-8", |charset| charset.as_str());
    let text = format!("text/plain; charset={charset}").parse();
    answer.set_content_type(Some(&text.unwrap_or(mime::TEXT_PLAIN_UTF_8)));
    if let Some(headers) = &mut answer.headers {
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        // These would load something else.
        headers.remove(LINK);
        headers.remove(REFRESH);
    }
}

/// The type that the server declares. If the network code can't read all of its parameters, only
/// the charset is kept.
fn mime_type(headers: &HeaderMap) -> Option<Mime> {
    extract_mime_type_as_mime(headers).or_else(|| {
        let mut declared = extract_mime_type_as_dataurl_mime(headers)?;
        declared.parameters.retain(|(name, value)| {
            let is_safe = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
            name == "charset" && !value.is_empty() && value.bytes().all(is_safe)
        });
        declared.to_string().parse().ok()
    })
}

/// The type in front of what can't be read, such as in `text/plain charset=utf-8`. If that isn't a
/// type either, it's text. None if the server didn't try to give one.
fn start_of_type(headers: &HeaderMap) -> Option<Mime> {
    let mut values = headers
        .get_all(CONTENT_TYPE)
        .iter()
        .map(HeaderValue::as_bytes);
    let value = values.rfind(|value| value.contains(&b'/'))?.trim_ascii();
    let start = value.split(|byte| b" \t;,(".contains(byte)).next()?;
    let start = str::from_utf8(start)
        .ok()
        .and_then(|start| start.parse().ok());
    Some(start.unwrap_or(mime::TEXT_PLAIN))
}

/// Whether the browser shows a page of its own instead of this answer, because of its type. That
/// page has an origin of its own.
pub(crate) fn cannot_be_shown(answer: &Metadata) -> bool {
    type_for_page(answer).is_some_and(|kind| {
        matches!(
            MimeClassifier::get_media_type(&kind),
            None | Some(MediaType::Font)
        )
    })
}

/// The browser's own page shows what is in it, and has nothing else to do with the site.
pub(crate) fn is_pdf(answer: &Metadata) -> bool {
    type_for_page(answer) == Some(mime::APPLICATION_PDF)
}

/// The type that the page code gets, without its parameters.
fn type_for_page(answer: &Metadata) -> Option<Mime> {
    let mut answer = answer.clone();
    clean_type(&mut answer);
    let kind = Mime::from(answer.content_type?.0);
    Some(kind.essence_str().parse().unwrap_or(mime::TEXT_PLAIN))
}

/// Whether this goes to the person as a file, see `downloads.rs`. An error stays a page, and for PDFs
/// the browser has a page of its own.
pub(crate) fn is_file(answer: &Metadata) -> bool {
    is_download(answer) || answer.status.is_success() && cannot_be_shown(answer) && !is_pdf(answer)
}

/// Leaves only what the other site shows to scripts, and what the page code needs.
fn remove_hidden(metadata: &mut FetchMetadata) {
    let mut kept = match metadata {
        FetchMetadata::Filtered {
            filtered: FilteredMetadata::Basic(shown) | FilteredMetadata::Cors(shown),
            ..
        } => shown.headers.0.clone(),
        _ => HeaderMap::new(),
    };
    let answer = whole(metadata);
    if let Some(headers) = &mut answer.headers {
        for name in NEEDED_HEADERS {
            if !kept.contains_key(&name) {
                for value in headers.0.get_all(&name) {
                    kept.append(name.clone(), value.clone());
                }
            }
        }
        headers.0 = kept;
    }
    answer.location_url = None;
    answer.tls_security_info = None;
}

/// The network code checks this as well, but only if the process says for which page it asks.
/// <https://fetch.spec.whatwg.org/#cross-origin-resource-policy-header>
fn is_only_for_its_site(headers: &HeaderMap) -> bool {
    headers
        .get("cross-origin-resource-policy")
        .is_some_and(|policy| matches!(policy.as_bytes(), b"same-origin" | b"same-site"))
}

/// Whether the network code has undone everything that was done to the body. This has to follow
/// its `Decoder::detect`, which undoes one of these if it's alone in its header.
fn is_readable(headers: &HeaderMap) -> bool {
    let mut encodings = [CONTENT_ENCODING, TRANSFER_ENCODING]
        .iter()
        .filter_map(|name| get_decode_and_split_header_name(name.as_str(), headers))
        .flatten()
        .filter(|name| {
            !["", "chunked", "identity", "none", "utf-8"]
                .iter()
                .any(|harmless| name.eq_ignore_ascii_case(harmless))
        });
    let undone = [CONTENT_ENCODING, TRANSFER_ENCODING]
        .iter()
        .flat_map(|name| headers.get_all(name))
        .any(|value| matches!(value.as_bytes(), b"gzip" | b"br" | b"deflate" | b"zstd"));
    match encodings.next() {
        None => true,
        Some(_) => undone && encodings.next().is_none(),
    }
}

/// Whether a part of a file is its first part.
fn starts_at_the_beginning(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_RANGE)
        .and_then(|range| range.to_str().ok())
        .and_then(|range| range.trim_start().strip_prefix("bytes"))
        .is_some_and(|range| range.trim_start().starts_with("0-"))
}

fn is_media(sample: &[u8]) -> bool {
    let found = MimeClassifier::default().classify(
        LoadContext::AudioVideo,
        NoSniffFlag::Off,
        ApacheBugFlag::Off,
        &None,
        sample,
    );
    matches!(found.type_().as_str(), "audio" | "video") || found.essence_str() == "application/ogg"
}

fn declared_type(headers: &HeaderMap) -> Declared {
    let values = get_decode_and_split_header_name(CONTENT_TYPE.as_str(), headers);
    let mut declared = None;
    let mut is_certain = true;
    let mut has_invalid = false;
    for value in values.unwrap_or_default() {
        let single = HeaderValue::from_bytes(value.as_bytes())
            .ok()
            .and_then(|value| mime_type(&HeaderMap::from_iter([(CONTENT_TYPE, value)])));
        let Some(single) = single else {
            has_invalid = true;
            continue;
        };
        let next = if MimeClassifier::is_javascript(&single) {
            Declared::ForPages
        } else {
            declared_by(single.essence_str())
        };
        is_certain &= next != Declared::ForPages
            && (next != Declared::Unclear || single.essence_str() == "text/plain");
        declared = Some(match declared {
            Some(Declared::Private) => Declared::Private,
            Some(before) if before != next && next != Declared::Private => Declared::Unclear,
            _ => next,
        });
    }
    match declared {
        None => Declared::Unclear,
        // The page code could take it for something else.
        Some(Declared::ForPages) if has_invalid => Declared::Unclear,
        // The server insists on its type.
        Some(_) if is_certain && determine_nosniff(headers) => Declared::Private,
        Some(declared) => declared,
    }
}

fn declared_by(essence: &str) -> Declared {
    match essence {
        "text/html" | "text/xml" | "application/xml" => return Declared::Markup,
        "application/json" | "text/json" => return Declared::Json,
        "application/ogg"
        | "application/vnd.ms-fontobject"
        | "application/vnd.ms-opentype"
        | "text/css" => return Declared::ForPages,
        // Lists of addresses.
        "application/vnd.apple.mpegurl"
        | "application/x-mpegurl"
        | "audio/mpegurl"
        | "audio/x-mpegurl"
        // Office documents.
        | "application/msexcel"
        | "application/mspowerpoint"
        | "application/msword"
        | "application/msword-template"
        | "application/rtf"
        | "application/vnd.ces-quickpoint"
        | "application/vnd.ces-quicksheet"
        | "application/vnd.ces-quickword"
        | "application/vnd.ms-outlook"
        | "application/vnd.msword"
        | "application/vnd.presentation-openxml"
        | "application/vnd.presentation-openxmlm"
        | "application/vnd.spreadsheet-openxml"
        | "application/vnd.wordprocessing-openxml"
        | "application/x-rtf"
        | "text/richtext"
        | "text/rtf"
        // Documents to print.
        | "application/acrobat"
        | "application/pdf"
        | "application/postscript"
        | "application/vnd.pdf"
        | "application/x-bzpdf"
        | "application/x-gzpdf"
        | "application/x-pdf"
        | "text/pdf"
        | "text/x-pdf"
        // Archives.
        | "application/bzip2"
        | "application/gzip"
        | "application/java-archive"
        | "application/vnd.rar"
        | "application/x-7z-compressed"
        | "application/x-bzip"
        | "application/x-bzip2"
        | "application/x-compress"
        | "application/x-compressed"
        | "application/x-gtar"
        | "application/x-gzip"
        | "application/x-rar-compressed"
        | "application/x-tar"
        | "application/x-xz"
        | "application/x-zip-compressed"
        | "application/zip"
        | "application/zstd"
        // Data for programs.
        | "application/cbor"
        | "application/grpc"
        | "application/json-seq"
        | "application/jsonl"
        | "application/msgpack"
        | "application/ndjson"
        | "application/protobuf"
        | "application/signed-exchange"
        | "application/vnd.google.protobuf"
        | "application/vnd.msgpack"
        | "application/x-msgpack"
        | "application/x-ndjson"
        | "application/x-protobuf"
        | "application/x-protobuffer"
        | "application/x-sqlite3"
        | "application/x-yaml"
        | "application/yaml"
        | "text/event-stream"
        | "text/vnd.yaml"
        | "text/x-yaml"
        | "text/yaml"
        // Tables, calendars and contacts.
        | "application/csv"
        | "text/calendar"
        | "text/comma-separated-values"
        | "text/csv"
        | "text/directory"
        | "text/tab-separated-values"
        | "text/vcard"
        | "text/vtt"
        | "text/x-csv"
        | "text/x-vcalendar"
        | "text/x-vcard"
        // Several files in one.
        | "message/rfc822"
        | "multipart/byteranges"
        | "multipart/mixed"
        | "multipart/signed" => return Declared::Private,
        _ => {}
    }
    let starts_with = |starts: &[&str]| starts.iter().any(|start| essence.starts_with(start));
    if starts_with(&[
        "application/vnd.ms-excel",
        "application/vnd.ms-powerpoint",
        "application/vnd.ms-word",
        "application/vnd.oasis.opendocument",
        "application/vnd.openxmlformats-officedocument",
    ]) {
        Declared::Private
    } else if starts_with(&[
        "application/font-",
        "application/x-font-",
        "audio/",
        "font/",
        "image/",
        "video/",
    ]) {
        Declared::ForPages
    } else if essence.ends_with("+xml") {
        Declared::Markup
    } else if essence.ends_with("+json") {
        Declared::Json
    } else {
        Declared::Unclear
    }
}

fn judge(declared: Declared, sample: &[u8], is_all: bool) -> Verdict {
    if declared == Declared::ForPages {
        return Verdict::Fine;
    }
    let (sample, is_utf16) = match sample {
        // The start of a byte order mark or of text in UTF-16.
        [0] | [0xef] | [0xef, 0xbb] | [0xfe] | [0xff] => return Verdict::NeedMore,
        [0xef, 0xbb, 0xbf, rest @ ..] => (rest, false),
        [0xfe, 0xff, rest @ ..] | [0xff, 0xfe, rest @ ..] => (rest, true),
        [0, 0, ..] => (sample, false),
        [0, ..] | [_, 0, ..] => (sample, true),
        _ => (sample, false),
    };
    // UTF-16 text has zeros between the letters of the markup that this looks for.
    let without_zeros: Vec<u8>;
    let sample = if is_utf16 {
        without_zeros = sample.iter().copied().filter(|byte| *byte != 0).collect();
        &without_zeros[..]
    } else {
        sample
    };

    let mut verdict = Verdict::Fine;
    for check in [
        // Put in front of private JSON so that it can't be used as a script.
        starts_with_script_breaker(sample),
        looks_like_markup(sample),
        looks_like_json(sample, declared, is_all),
    ] {
        match check {
            Verdict::Private => return Verdict::Private,
            Verdict::NeedMore => verdict = Verdict::NeedMore,
            Verdict::Fine => {}
        }
    }
    verdict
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

fn looks_like_json(sample: &[u8], declared: Declared, is_all: bool) -> Verdict {
    let sample = sample.trim_ascii_start();
    // A server that says it's JSON needs only a first letter that agrees. A script that has
    // JSON's type by mistake starts with a name, or with a text such as "use strict" that more
    // follows after.
    if declared == Declared::Json {
        return match sample {
            [] => Verdict::NeedMore,
            [b'{' | b'[' | b'-' | b'0'..=b'9', ..] => Verdict::Private,
            [b'"', text @ ..] => match after_text(text) {
                Some([_, ..]) => Verdict::Fine,
                _ if is_all => Verdict::Private,
                _ => Verdict::NeedMore,
            },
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
    match after_text(name) {
        None | Some([]) => Verdict::NeedMore,
        Some([b':', ..]) => Verdict::Private,
        Some(_) => Verdict::Fine,
    }
}

/// What follows after the text that `sample` starts in, or None if it doesn't end.
fn after_text(sample: &[u8]) -> Option<&[u8]> {
    let mut escaped = false;
    let end = sample.iter().position(|byte| {
        let is_end = *byte == b'"' && !escaped;
        escaped = *byte == b'\\' && !escaped;
        is_end
    })?;
    Some(sample[end + 1..].trim_ascii_start())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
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
            HeaderValue::from_bytes(content_type.as_bytes()).expect("test type"),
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

        let mut filter = filter(destination, RequestMode::NoCors, KnownMedia::default());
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
    fn a_refused_answer_has_no_body() {
        let mut filter = filter(
            Destination::None,
            RequestMode::CorsMode,
            KnownMedia::default(),
        );
        let id = RequestId::default();
        let refused = Err(NetworkError::CorsGeneral);
        let refused = filter.next(FetchResponseMsg::ProcessResponse(id, refused));
        assert!(matches!(
            refused[..],
            [FetchResponseMsg::ProcessResponse(_, Err(_))]
        ));
        let body = FetchResponseMsg::ProcessResponseChunk(id, b"secret"[..].into());
        assert!(filter.next(body).is_empty());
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
    /// The filter for an answer to a process of 192.0.2.1.
    fn filter(
        destination: Destination,
        mode: RequestMode,
        known_media: KnownMedia,
    ) -> AnswerFilter {
        AnswerFilter::new(
            Site::for_origin(&url("http://192.0.2.1/").origin()),
            url("http://192.0.2.2/answer"),
            destination,
            &mode,
            known_media,
        )
    }

    /// An answer of another site, for a request that didn't ask for permission to read it.
    struct Sent {
        address: &'static str,
        destination: Destination,
        headers: Vec<(&'static str, &'static str)>,
        status: u16,
        body: Vec<Vec<u8>>,
        tainting: fn(Metadata) -> FilteredMetadata,
        mode: RequestMode,
        cut_off: bool,
    }

    /// What the page got of it.
    #[derive(Debug, Default)]
    struct Received {
        metadata: Option<FetchMetadata>,
        body: Vec<u8>,
        failed: bool,
    }

    fn send(headers: &[(&'static str, &'static str)], body: &[&[u8]]) -> Sent {
        Sent {
            address: "http://192.0.2.2/answer",
            destination: Destination::Image,
            headers: headers.to_vec(),
            status: 200,
            body: body.iter().map(|chunk| chunk.to_vec()).collect(),
            tainting: |_| FilteredMetadata::Opaque,
            mode: RequestMode::NoCors,
            cut_off: false,
        }
    }

    impl Sent {
        fn filter(&self) -> AnswerFilter {
            filter(self.destination, self.mode.clone(), KnownMedia::default())
        }

        fn arrive(self) -> Received {
            let filter = self.filter();
            self.arrive_through(filter)
        }

        fn arrive_through(self, mut filter: AnswerFilter) -> Received {
            let id = RequestId::default();
            let mut metadata = Metadata::default(url(self.address));
            metadata.headers = Some(hyper_serde::Serde(HeaderMap::from_iter(
                self.headers.iter().map(|(name, value)| {
                    (
                        HeaderName::from_static(name),
                        HeaderValue::from_bytes(value.as_bytes()).unwrap(),
                    )
                }),
            )));
            metadata.content_type = self
                .headers
                .iter()
                .find(|(name, _)| *name == "content-type")
                .and_then(|(_, value)| value.parse().ok())
                .map(hyper_serde::Serde);
            metadata.status = HttpStatus::new_raw(self.status, vec![]);
            let mut messages = vec![FetchResponseMsg::ProcessResponse(
                id,
                Ok(FetchMetadata::Filtered {
                    filtered: (self.tainting)(metadata.clone()),
                    unsafe_: metadata,
                }),
            )];
            for chunk in self.body {
                messages.push(FetchResponseMsg::ProcessResponseChunk(id, chunk.into()));
            }
            messages.push(FetchResponseMsg::ProcessResponseEOF(
                id,
                Ok(()),
                ResourceFetchTiming::new(ResourceTimingType::Resource),
            ));
            let mut received = Received::default();
            for message in messages {
                if self.cut_off && matches!(message, FetchResponseMsg::ProcessResponseEOF(..)) {
                    filter.cut_off();
                }
                for message in filter.next(message) {
                    match message {
                        FetchResponseMsg::ProcessResponse(_, Ok(metadata)) => {
                            received.metadata = Some(metadata);
                        }
                        FetchResponseMsg::ProcessResponse(_, Err(_)) => received.failed = true,
                        FetchResponseMsg::ProcessResponseChunk(_, chunk) => {
                            received.body.extend(chunk);
                        }
                        _ => {}
                    }
                }
            }
            received
        }
    }

    impl Received {
        fn header(&self, name: &str) -> bool {
            let metadata = self.metadata.as_ref().unwrap().metadata();
            metadata
                .headers
                .as_ref()
                .is_some_and(|headers| headers.contains_key(name))
        }
    }

    #[test]
    fn a_server_can_keep_its_answers_to_itself() {
        for policy in ["same-origin", "same-site"] {
            let headers = [
                ("content-type", "image/png"),
                ("cross-origin-resource-policy", policy),
            ];
            assert!(send(&headers, &[b"\x89PNG"]).arrive().failed, "{policy}");
            let mut own = send(&headers, &[b"\x89PNG"]);
            own.address = "http://192.0.2.1/answer";
            assert!(!own.arrive().failed, "{policy}");
        }
        let headers = [
            ("content-type", "image/png"),
            ("cross-origin-resource-policy", "cross-origin"),
        ];
        assert!(!send(&headers, &[b"\x89PNG"]).arrive().failed);
    }

    #[test]
    fn cookies_for_servers_never_arrive() {
        let headers = [
            ("content-type", "text/html"),
            ("set-cookie", "a=1"),
            ("set-cookie2", "a=1"),
            ("refresh", "1"),
        ];
        for mode in [
            RequestMode::NoCors,
            RequestMode::CorsMode,
            RequestMode::SameOrigin,
            RequestMode::Navigate,
        ] {
            let mut own = send(&headers, &[b"<p>"]);
            own.address = "http://192.0.2.1/answer";
            own.mode = mode.clone();
            own.tainting = |metadata| FilteredMetadata::Basic(metadata.into());
            let received = own.arrive();
            assert!(!received.header("set-cookie"), "{mode:?}");
            assert!(!received.header("set-cookie2"), "{mode:?}");
            // Page loads need the other headers.
            assert!(received.header("refresh"), "{mode:?}");
            assert_eq!(received.body, b"<p>");
        }
    }

    #[test]
    fn pages_only_get_headers_that_the_other_site_shows() {
        let headers = [
            ("content-type", "application/json"),
            ("x-content-type-options", "nosniff"),
            ("x-shown", "1"),
            ("x-hidden", "1"),
            ("location", "http://192.0.2.2/secret"),
        ];
        let mut asked = send(&headers, &[b"[1]"]);
        asked.mode = RequestMode::CorsMode;
        asked.tainting = |mut metadata| {
            let headers = metadata.headers.as_mut().unwrap();
            headers.remove("x-content-type-options");
            headers.remove("x-hidden");
            headers.remove("location");
            FilteredMetadata::Cors(metadata.into())
        };
        let received = asked.arrive();
        assert_eq!(received.body, b"[1]");
        for name in ["content-type", "x-content-type-options", "x-shown"] {
            assert!(received.header(name), "{name}");
        }
        for name in ["x-hidden", "location"] {
            assert!(!received.header(name), "{name}");
        }

        let not_asked = send(
            &[("content-type", "image/png"), ("x-hidden", "1")],
            &[b"\x89PNG"],
        )
        .arrive();
        assert!(not_asked.header("content-type"));
        assert!(!not_asked.header("x-hidden"));
    }

    /// What the page code gets for a page load of its own site.
    fn load(status: u16, headers: &[(&'static str, &'static str)]) -> Received {
        let mut own = send(headers, &[b"<p>"]);
        own.destination = Destination::Document;
        own.address = "http://192.0.2.1/answer";
        own.mode = RequestMode::Navigate;
        own.status = status;
        own.tainting = |metadata| FilteredMetadata::Basic(metadata.into());
        own.arrive()
    }

    #[test]
    fn a_file_to_save_is_not_a_page() {
        for value in [
            "attachment",
            "ATTACHMENT; filename=a.html",
            " attachment ;filename=\"inline\"",
            "other",
        ] {
            let headers = [
                ("content-type", "text/html"),
                ("content-disposition", value),
            ];
            for status in [200, 302, 404] {
                let received = load(status, &headers);
                let answer = received.metadata.as_ref().unwrap().metadata();
                assert_eq!(answer.status.raw_code(), 204, "{value}");
                assert!(received.body.is_empty(), "{value}");
                assert!(!received.failed, "{value}");
            }
        }
        for value in [
            "inline",
            "Inline; filename=attachment",
            "filename=a.html",
            "",
        ] {
            let headers = [
                ("content-type", "text/html"),
                ("content-disposition", value),
            ];
            assert_eq!(load(200, &headers).body, b"<p>", "{value}");
        }
    }

    #[test]
    fn the_source_of_a_page_is_a_text() {
        for (kind, expected) in [
            ("text/html", "text/plain; charset=utf-8"),
            ("text/html; charset=latin1", "text/plain; charset=latin1"),
            ("application/xhtml+xml", "text/plain; charset=utf-8"),
            ("image/svg+xml", "text/plain; charset=utf-8"),
            ("application/json", "text/plain; charset=utf-8"),
            ("image/png", "image/png"),
        ] {
            let mut filter = filter(
                Destination::Document,
                RequestMode::Navigate,
                KnownMedia::default(),
            );
            filter.show_source();
            let mut answer = Metadata::default(url("http://192.0.2.2/answer"));
            answer.set_content_type(kind.parse().ok().as_ref());
            let headers = &mut answer.headers.as_mut().unwrap().0;
            headers.insert(REFRESH, HeaderValue::from_static("0; url=/other"));
            let answer = Ok(FetchMetadata::Unfiltered(answer));
            let id = RequestId::default();
            let mut messages = filter.next(FetchResponseMsg::ProcessResponse(id, answer));
            let Some(FetchResponseMsg::ProcessResponse(_, Ok(answer))) = messages.pop() else {
                panic!("the page gets no answer");
            };
            let headers = &answer.metadata().headers.as_ref().unwrap().0;
            assert_eq!(headers[CONTENT_TYPE], expected);
            assert_eq!(headers.contains_key(REFRESH), kind == expected);
        }
    }

    #[test]
    fn a_page_without_a_type_is_not_guessed_if_the_server_says_so() {
        let kind = |headers: &[_]| {
            let received = load(200, headers);
            let answer = received.metadata.unwrap().metadata().clone();
            answer.content_type.map(|kind| kind.0.to_string())
        };
        let nosniff = ("x-content-type-options", "nosniff");
        assert_eq!(kind(&[nosniff]).unwrap(), "text/plain");
        for unknown in ["unknown/unknown", "application/unknown", "*/*"] {
            let headers = [("content-type", unknown), nosniff];
            assert_eq!(kind(&headers).unwrap(), "text/plain");
        }
        assert_eq!(
            kind(&[("content-type", "text/html"), nosniff]).unwrap(),
            "text/html"
        );
        assert_eq!(kind(&[]), None);
        assert_eq!(kind(&[("content-type", "nothing")]), None);
    }

    #[test]
    fn a_type_with_strange_parameters_still_counts() {
        for value in [
            "text/plain; name=\"a\\\"b.txt\"",
            "text/plain; charset=\"\"",
            "image/png; name=\"a\\\"b.png\"",
            "application/json; charset=\"\"",
            "text/css; name=\"a\tb\"",
        ] {
            let received = load(200, &[("content-type", value)]);
            let shown = received.metadata.unwrap().metadata().clone();
            let kind = shown.content_type.unwrap().0.to_string();
            assert_eq!(kind, value.split(';').next().unwrap(), "{value}");
            assert_eq!(shown.charset, None, "{value}");
        }
        let value = "text/html; charset=windows-1251; x=\"\"";
        let received = load(200, &[("content-type", value)]);
        let shown = received.metadata.unwrap().metadata().clone();
        assert_eq!(shown.charset.as_deref(), Some("windows-1251"));
        for value in [
            "application/json; charset=\"\"",
            "text/csv; header=\"\"",
            "text/csv; name=\"é\"; x=\"\"",
        ] {
            let received = receive(value, true, &[b"secret"], Destination::Image);
            assert_eq!(received, None, "{value} for another site");
        }
    }

    #[test]
    fn a_type_that_cannot_be_read_is_not_guessed() {
        for (value, expected) in [
            ("text/plain charset=utf-8", "text/plain"),
            ("image/png x", "image/png"),
            ("application/json charset=utf-8", "application/json"),
            ("text/plain (notes)", "text/plain"),
            ("text/plain:charset=utf-8", "text/plain"),
            ("text/plain/x", "text/plain"),
            ("\"text/plain\"", "text/plain"),
            ("text/plain\u{a0}", "text/plain"),
            ("text/html charset=utf-8", "text/html"),
            ("/", "text/plain"),
        ] {
            let received = load(200, &[("content-type", value)]);
            let shown = received.metadata.unwrap().metadata().clone();
            assert_eq!(
                shown.content_type.unwrap().0.to_string(),
                expected,
                "{value}"
            );
        }
    }

    #[test]
    fn what_no_page_can_show_is_a_file() {
        for (value, is_file) in [
            ("application/octet-stream", true),
            ("application/octet-stream x", true),
            ("text/csv; header=\"\"", true),
            ("application/zip", true),
            ("font/woff2", true),
            ("application/pdf", false),
            ("text/plain", false),
            ("image/png", false),
            ("nothing", false),
        ] {
            for status in [200, 404] {
                let received = load(status, &[("content-type", value)]);
                let shown = received.metadata.unwrap().metadata().clone();
                let is_kept = shown.status.raw_code() == 204;
                assert_eq!(is_kept, is_file && status == 200, "{value} {status}");
            }
        }
    }

    #[test]
    fn only_xml_that_is_meant_as_a_page_is_one() {
        let kind = |value| {
            let received = load(200, &[("content-type", value)]);
            let shown = received.metadata.unwrap().metadata().clone();
            shown.content_type.unwrap().0.to_string()
        };
        for page in [
            "text/xml",
            "application/xml",
            "application/xhtml+xml",
            "image/svg+xml",
        ] {
            assert_eq!(kind(page), page);
        }
        for data in [
            "application/gpx+xml",
            "application/rss+xml; a=b",
            "text/x+xml",
        ] {
            assert_eq!(kind(data), "text/plain; charset=utf-8", "{data}");
        }
    }

    #[test]
    fn sandboxed_pages_can_be_redirected() {
        let address = "http://192.0.2.1/answer";
        let mut metadata = Metadata::default(url(address));
        metadata.location_url = Some(Ok(url("http://192.0.2.1/moved")));
        metadata.status = HttpStatus::new_raw(302, vec![]);
        let mut filter = AnswerFilter::new(
            // It has no data of its own, not even at the address that it's from.
            Site::default(),
            url(address),
            Destination::IFrame,
            &RequestMode::Navigate,
            KnownMedia::default(),
        );
        let answer = Ok(FetchMetadata::Unfiltered(metadata));
        let id = RequestId::default();
        let messages = filter.next(FetchResponseMsg::ProcessResponse(id, answer));
        let [FetchResponseMsg::ProcessResponse(_, Ok(answer))] = &messages[..] else {
            panic!("expected the answer");
        };
        assert!(answer.metadata().location_url.is_some());
    }

    #[test]
    fn an_empty_answer_says_nothing() {
        for (status, succeeds) in [(200, true), (204, true), (404, false)] {
            for content_type in ["text/html", "image/png"] {
                let mut empty = send(&[("content-type", content_type), ("etag", "1")], &[b""]);
                empty.address = "http://192.0.2.2/secret";
                empty.status = status;
                let received = empty.arrive();
                assert!(!received.failed);
                assert!(received.body.is_empty());
                let metadata = received.metadata.as_ref().unwrap().metadata();
                assert_eq!(metadata.final_url, url("http://192.0.2.2/answer"));
                assert_eq!(metadata.status.is_success(), succeeds);
                assert!(!received.header("etag"));
            }
        }
    }

    #[test]
    fn types_that_pages_cannot_use_are_blocked() {
        for content_type in [
            "application/vnd.ms-excel",
            "application/vnd.oasis.opendocument.text",
            "application/x-protobuffer",
            "application/x-pdf",
            "application/x-7z-compressed",
            "application/yaml",
            "application/rtf",
            "multipart/signed",
            "text/calendar",
            "text/tab-separated-values",
            "text/vcard",
            "text/csv, text/css",
        ] {
            let received = send(&[("content-type", content_type)], &[b"data"]).arrive();
            assert!(received.failed, "{content_type}");
        }
        // Fonts and icons for old browsers.
        let font = [("content-type", "application/vnd.ms-fontobject")];
        assert!(!send(&font, &[b"data"]).arrive().failed);
    }

    #[test]
    fn a_style_sheet_has_to_be_one() {
        let style = |headers: &[(&'static str, &'static str)]| {
            let mut sheet = send(headers, &[b"{}:root{--x:words"]);
            sheet.destination = Destination::Style;
            sheet.arrive()
        };
        assert!(!style(&[("content-type", "text/css; charset=utf-8")]).failed);
        assert!(style(&[]).failed);
        for content_type in ["text/plain", "text/html", "application/octet-stream"] {
            assert!(
                style(&[("content-type", content_type)]).failed,
                "{content_type}"
            );
        }
    }

    #[test]
    fn unclear_types_are_looked_at() {
        let page = &b"<!doctype html>"[..];
        for headers in [
            &[("content-type", "html")][..],
            &[("content-type", "text/css, html")],
            &[("content-type", "text/css"), ("content-type", "text/plain")],
            &[("content-type", "application/octet-stream")],
            &[("content-type", "application/json")],
            &[],
        ] {
            assert!(send(headers, &[page]).arrive().failed, "{headers:?}");
        }
        let octets = [
            ("content-type", "application/octet-stream"),
            ("x-content-type-options", "nosniff"),
        ];
        assert_eq!(send(&octets, &[b"\x89PNG"]).arrive().body, b"\x89PNG");
    }

    #[test]
    fn encoded_answers_that_cannot_be_looked_at_are_blocked() {
        let squeezed = &b"\x1f\x8b"[..];
        for encoding in ["x-gzip", "GZIP", "gzip, gzip", "compress"] {
            let headers = [
                ("content-type", "text/html"),
                ("content-encoding", encoding),
            ];
            assert!(send(&headers, &[squeezed]).arrive().failed, "{encoding}");
        }
        for encoding in ["gzip", "br", "identity", "utf-8"] {
            let headers = [
                ("content-type", "text/html"),
                ("content-encoding", encoding),
            ];
            assert!(!send(&headers, &[b"x = 1"]).arrive().failed, "{encoding}");
        }
    }

    #[test]
    fn parts_of_a_file_need_a_known_beginning() {
        let media = KnownMedia::default();
        let part = |headers: &[(&'static str, &'static str)], body: &[u8]| {
            let mut part = send(headers, &[body]);
            part.status = 206;
            part.destination = Destination::Video;
            let filter = filter(part.destination, part.mode.clone(), media.clone());
            part.arrive_through(filter)
        };
        let middle = [("content-range", "bytes 100-200/1000")];
        assert!(part(&middle, b"secret").failed);
        assert!(part(&[], b"secret").failed);
        // Ends too early to tell.
        let start = [("content-range", "bytes 0-10/1000")];
        assert!(part(&start, b"{\"secret").failed);

        // Seeking in a video.
        let video = [
            ("content-type", "video/mp4"),
            ("content-range", "bytes 100-200/1000"),
        ];
        let received = part(&video, b"data");
        assert!(received.header("content-range"));
        assert_eq!(received.body, b"data");
        assert!(!part(&start, b"OggS\0 a video without a type").failed);
        assert_eq!(part(&middle, b"data").body, b"data");
    }

    #[test]
    fn text_in_disguise_is_recognized() {
        let html = [("content-type", "text/html")];
        let comment = [&b"<!--"[..], &[b' '; 5000], b"-->"].concat();
        for body in [
            &[&b"\xef"[..], b"\xbb", b"\xbf", b"<html>"][..],
            &[b"\xff", b"\xfe<", b"\0h\0t\0m\0l\0"],
            &[b"<\0h\0t\0m\0l\0"],
            &[&comment, b"<html>"],
        ] {
            assert!(send(&html, body).arrive().failed);
        }
    }

    #[test]
    fn an_answer_that_was_cut_off_must_be_clear() {
        let html = [("content-type", "text/html")];
        let mut cut_off = send(&html, &[b"<!-- secret"]);
        cut_off.cut_off = true;
        assert!(cut_off.arrive().failed);
        assert!(!send(&html, &[b"<!-- x\ny = 1"]).arrive().failed);
    }

    #[test]
    fn scripts_with_the_type_of_data_still_arrive() {
        let json = [("content-type", "application/json")];
        for script in [
            &b"'use strict'; x"[..],
            b"\"use strict\";\nx = 1",
            b"\"a\\\"b\"\n;",
        ] {
            assert_eq!(send(&json, &[script]).arrive().body, script);
        }
        for data in [&b"\"a secret\""[..], b"\"a secret\" \n", b"\"unfinished"] {
            assert!(send(&json, &[data]).arrive().failed);
        }
    }
}
