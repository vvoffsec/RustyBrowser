/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Puts a page and all that it shows in one file. A script of the browser says what there is in the
//! page. Everything else is loaded here, where the scripts of the page can't see it, because it may be
//! from other sites.

mod addresses;

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bytes::Bytes;
use embedder_traits::{JSValue, JavaScriptEvaluationError, JavaScriptEvaluationId};
use encoding_rs::{Encoding, UTF_8};
use js::context::JSContext;
use net_traits::request::{CorsSettings, Destination, RequestId};
use net_traits::{FetchMetadata, NetworkError, ResourceFetchTiming};
use script_bindings::inheritance::Castable;
use serde::Deserialize;
use servo_base::generic_channel::GenericSender;
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::ScriptToConstellationMessage;
use servo_url::ServoUrl;
use timers::TimerEventRequest;

use self::addresses::Kind;
use crate::dom::csp::Violation;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use crate::fetch::fetch::{RequestWithGlobalScope, create_a_potential_cors_request};
use crate::fetch::network_listener::FetchResponseListener;

/// What can't be had within these limits keeps its address.
const MOST_FILES: usize = 1000;
const MOST_BYTES: usize = 100 << 20;
/// How many style sheets can be inside each other.
const DEEPEST: usize = 4;
const PATIENCE: Duration = Duration::from_secs(20);

/// A part of the file, as the script sends it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Part {
    Text(String),
    /// Belongs in an attribute.
    Image {
        image: ServoUrl,
    },
    /// Belongs in a `<style>`.
    Link {
        link: ServoUrl,
    },
    Rules {
        sheet: Sheet,
        in_attribute: bool,
    },
}

type Key = (ServoUrl, Kind);

#[derive(Deserialize)]
struct Sheet {
    text: String,
    base: ServoUrl,
    /// The bytes of each address in the text, where it leads, and as what. None if the page doesn't
    /// need it.
    #[serde(skip)]
    places: Vec<(Range<usize>, ServoUrl, Option<Kind>)>,
}

enum File {
    Data { kind: String, bytes: Vec<u8> },
    Sheet(Sheet),
}

/// Whom the finished file goes to.
pub(crate) struct Answer {
    pub(crate) webview_id: WebViewId,
    pub(crate) page: PipelineId,
    pub(crate) id: JavaScriptEvaluationId,
    pub(crate) sender: GenericSender<(WebViewId, PipelineId, ScriptToConstellationMessage)>,
}

impl Answer {
    pub(crate) fn send(self, text: Result<String, JavaScriptEvaluationError>) {
        let message = ScriptToConstellationMessage::FinishJavaScriptEvaluation(
            self.id,
            text.map(JSValue::String),
        );
        let _ = self.sender.send((self.webview_id, self.page, message));
    }
}

struct Saving {
    /// None once it's sent.
    answer: Option<Answer>,
    parts: Vec<Part>,
    /// All that are in the page. A font for other ones isn't needed.
    letters: BTreeSet<u32>,
    /// None as long as one hasn't come.
    files: HashMap<Key, Option<File>>,
    arriving: usize,
    bytes: usize,
}

impl Drop for Saving {
    /// The page has gone before all was there.
    fn drop(&mut self) {
        if let Some(answer) = self.answer.take() {
            answer.send(Err(JavaScriptEvaluationError::WebViewNotReady));
        }
    }
}

/// Begins with what the script has said. The answer comes once everything is there, or after a while
/// without the rest.
pub(crate) fn start(window: &Window, said: &str, answer: Answer) {
    let Ok(mut parts) = serde_json::from_str::<Vec<Part>>(said) else {
        return answer.send(Err(JavaScriptEvaluationError::InternalError));
    };
    let letters = said.chars().map(u32::from).collect();
    let mut wanted = Vec::new();
    for part in &mut parts {
        match part {
            Part::Text(_) => {},
            Part::Image { image } => wanted.push((image.clone(), Kind::Image)),
            Part::Link { link } => wanted.push((link.clone(), Kind::Style)),
            Part::Rules { sheet, .. } => wanted.extend(sheet.read(&letters)),
        }
    }
    let saving = Arc::new(Mutex::new(Saving {
        answer: Some(answer),
        parts,
        letters,
        files: HashMap::new(),
        arriving: 0,
        bytes: 0,
    }));
    let global = window.upcast::<GlobalScope>();
    let end: Weak<_> = Arc::downgrade(&saving);
    global.schedule_timer(TimerEventRequest {
        callback: Box::new(move || {
            if let Some(saving) = end.upgrade() {
                lock(&saving).finish();
            }
        }),
        duration: PATIENCE,
    });
    load(global, &saving, wanted);
}

fn lock(saving: &Mutex<Saving>) -> std::sync::MutexGuard<'_, Saving> {
    saving.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Loads what hasn't been asked for yet. If there is nothing left to wait for, that was all.
fn load(global: &GlobalScope, saving: &Arc<Mutex<Saving>>, wanted: Vec<Key>) {
    let mut new = Vec::new();
    {
        let mut saving = lock(saving);
        for key in wanted {
            let key = (without_fragment(key.0), key.1);
            if saving.files.len() < MOST_FILES && !saving.files.contains_key(&key) {
                saving.files.insert(key.clone(), None);
                saving.arriving += 1;
                new.push(key);
            }
        }
        if saving.arriving == 0 {
            return saving.finish();
        }
    }
    for key in new {
        let (destination, cors) = match key.1 {
            Kind::Image => (Destination::Image, None),
            Kind::Style => (Destination::Style, None),
            Kind::Font => (Destination::Font, Some(CorsSettings::Anonymous)),
        };
        let request = create_a_potential_cors_request(
            global.webview_id(),
            key.0.clone(),
            destination,
            cors,
            None,
            global.get_referrer(),
        )
        .with_global_scope(global);
        let arriving = Arriving {
            saving: saving.clone(),
            key,
            kind: String::new(),
            charset: None,
            bytes: None,
        };
        let task_source = global.task_manager().networking_task_source().into();
        global.fetch(request, arriving, task_source);
    }
}

fn without_fragment(mut url: ServoUrl) -> ServoUrl {
    url.as_mut_url().set_fragment(None);
    url
}

impl Saving {
    fn finish(&mut self) {
        let Some(answer) = self.answer.take() else {
            return;
        };
        let mut room = MOST_BYTES;
        let mut text = String::new();
        for part in &self.parts {
            match part {
                Part::Text(part) => text += part,
                Part::Image { image } => {
                    text += &in_attribute(&self.address(image, Some(Kind::Image), 0, &mut room));
                },
                Part::Rules {
                    sheet,
                    in_attribute: true,
                } => text += &in_attribute(&self.sheet(sheet, 0, &mut room)),
                Part::Rules { sheet, .. } => text += &in_style(&self.sheet(sheet, 0, &mut room)),
                Part::Link { link } => {
                    let key = (without_fragment(link.clone()), Kind::Style);
                    text += &match self.files.get(&key) {
                        Some(Some(File::Sheet(sheet))) => {
                            in_style(&self.sheet(sheet, 0, &mut room))
                        },
                        _ => format!("@import {};", in_sheet(link.as_str())),
                    };
                },
            }
        }
        answer.send(Ok(text));
    }

    fn sheet(&self, sheet: &Sheet, depth: usize, room: &mut usize) -> String {
        *room = room.saturating_sub(sheet.text.len());
        let mut text = String::new();
        let mut end = 0;
        for (at, url, kind) in &sheet.places {
            text += &sheet.text[end..at.start];
            text += &in_sheet(&self.address(url, *kind, depth, room));
            end = at.end;
        }
        text + &sheet.text[end..]
    }

    /// The file itself as an address, if it's there and there is room for it.
    fn address(
        &self,
        url: &ServoUrl,
        kind: Option<Kind>,
        depth: usize,
        room: &mut usize,
    ) -> String {
        let file = kind.and_then(|kind| self.files.get(&(without_fragment(url.clone()), kind)));
        let (kind, data) = match file {
            Some(Some(File::Data { kind, bytes })) if bytes.len() / 3 * 4 < *room => {
                (&**kind, BASE64_STANDARD.encode(bytes))
            },
            Some(Some(File::Sheet(sheet))) if depth < DEEPEST && sheet.text.len() < *room => {
                let text = self.sheet(sheet, depth + 1, room);
                ("text/css;charset=utf-8", BASE64_STANDARD.encode(text))
            },
            _ => return url.to_string(),
        };
        *room = room.saturating_sub(data.len());
        let fragment = url.fragment().map(|it| format!("#{it}"));
        format!("data:{kind};base64,{data}{}", fragment.unwrap_or_default())
    }
}

fn in_attribute(text: &str) -> String {
    text.replace('&', "&amp;").replace('"', "&quot;")
}

/// Nothing in it may end the element.
fn in_style(text: &str) -> String {
    text.replace("</", "<\\/")
}

fn in_sheet(address: &str) -> String {
    let address = address.replace('\\', "\\\\").replace('"', "\\\"");
    format!("url(\"{address}\")")
}

impl Sheet {
    /// Finds the addresses. Returns what has to be loaded.
    fn read(&mut self, letters: &BTreeSet<u32>) -> Vec<Key> {
        for place in addresses::find(&self.text, letters) {
            if let Ok(url) = self.base.join(&place.address) {
                self.places.push((place.at, url, place.kind));
            }
        }
        let places = self.places.iter();
        places
            .filter_map(|(_, url, kind)| Some((url.clone(), (*kind)?)))
            .collect()
    }
}

struct Arriving {
    saving: Arc<Mutex<Saving>>,
    key: Key,
    kind: String,
    charset: Option<String>,
    /// None if the server doesn't have it, or if it's too large.
    bytes: Option<Vec<u8>>,
}

impl FetchResponseListener for Arriving {
    fn process_request_body(&mut self, _: &GlobalScope, _: RequestId) {}

    fn process_response(
        &mut self,
        _: &mut JSContext,
        _: &GlobalScope,
        _: RequestId,
        metadata: Result<FetchMetadata, NetworkError>,
    ) {
        let Ok(metadata) = metadata else { return };
        let metadata = metadata.metadata();
        if !metadata.status.is_success() {
            return;
        }
        let kind = metadata.content_type.as_ref();
        let kind = kind.map_or_else(String::new, |kind| kind.0.to_string());
        let kind = kind.split(';').next().unwrap_or_default().trim();
        let is_usual =
            |letter: char| letter.is_ascii_alphanumeric() || matches!(letter, '/' | '+' | '-' | '.');
        if kind.chars().all(is_usual) {
            self.kind = kind.to_owned();
        }
        self.charset.clone_from(&metadata.charset);
        self.bytes = Some(Vec::new());
    }

    fn process_response_chunk(
        &mut self,
        _: &mut JSContext,
        _: &GlobalScope,
        _: RequestId,
        chunk: Bytes,
    ) {
        let mut saving = lock(&self.saving);
        saving.bytes += chunk.len();
        // Nobody waits for it any more.
        if saving.bytes > MOST_BYTES || saving.answer.is_none() {
            self.bytes = None;
        }
        if let Some(bytes) = &mut self.bytes {
            bytes.extend_from_slice(&chunk);
        }
    }

    fn process_response_eof(
        self,
        _: &mut JSContext,
        global: &GlobalScope,
        _: RequestId,
        response: Result<(), NetworkError>,
        _: ResourceFetchTiming,
    ) {
        let mut wanted = Vec::new();
        {
            let mut saving = lock(&self.saving);
            saving.arriving -= 1;
            if saving.answer.is_none() {
                return;
            }
            let file = self.bytes.filter(|_| response.is_ok()).map(|bytes| {
                if self.key.1 != Kind::Style {
                    return File::Data {
                        kind: self.kind,
                        bytes,
                    };
                }
                let mut sheet = Sheet {
                    text: decode(&bytes, self.charset.as_deref()),
                    base: self.key.0.clone(),
                    places: Vec::new(),
                };
                wanted = sheet.read(&saving.letters);
                File::Sheet(sheet)
            });
            saving.files.insert(self.key, file);
        }
        load(global, &self.saving, wanted);
    }

    /// The page would learn what the style sheets of other sites load.
    fn process_csp_violations(
        &mut self,
        _: &mut JSContext,
        _: &GlobalScope,
        _: RequestId,
        _: Vec<Violation>,
    ) {
    }
}

/// <https://drafts.csswg.org/css-syntax/#input-byte-stream>
fn decode(bytes: &[u8], charset: Option<&str>) -> String {
    let named = || {
        let name = bytes.strip_prefix(b"@charset \"")?;
        let end = name.iter().position(|byte| *byte == b'"')?;
        Encoding::for_label(&name[..end])
    };
    let encoding = charset.and_then(|name| Encoding::for_label(name.as_bytes()));
    let encoding = encoding.or_else(named).unwrap_or(UTF_8);
    encoding.decode(bytes).0.into_owned()
}
