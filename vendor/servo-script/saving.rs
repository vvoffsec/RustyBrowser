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
use html5ever::ns;
use js::context::JSContext;
use net_traits::request::{CorsSettings, Destination, RequestId};
use net_traits::{FetchMetadata, LoadContext, Metadata, NetworkError, ResourceFetchTiming};
use pixels::CorsStatus;
use script_bindings::inheritance::Castable;
use serde::Deserialize;
use servo_base::generic_channel::GenericSender;
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::ScriptToConstellationMessage;
use servo_url::ServoUrl;
use timers::TimerEventRequest;
use uuid::Uuid;

use self::addresses::Kind;
use crate::css::stylesheet_loader::is_css;
use crate::dom::bindings::codegen::Bindings::DOMParserBinding::{DOMParserMethods, SupportedType};
use crate::dom::bindings::codegen::Bindings::HTMLTemplateElementBinding::HTMLTemplateElementMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::TrustedHTMLOrString;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::csp::Violation;
use crate::dom::document::Document;
use crate::dom::domparser::DOMParser;
use crate::dom::element::Element;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmltemplateelement::HTMLTemplateElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::trustedtypes::trustedhtml::TrustedHTML;
use crate::dom::window::Window;
use crate::fetch::fetch::{RequestWithGlobalScope, create_a_potential_cors_request};
use crate::fetch::network_listener::FetchResponseListener;

/// What can't be had within these limits keeps its address.
const MOST_FILES: usize = 1000;
const MOST_BYTES: usize = 100 << 20;
/// How many style sheets can be inside each other.
const DEEPEST: usize = 4;
const PATIENCE: Duration = Duration::from_secs(20);

/// Some browsers leave these out of a `<select>`, and read what's in them as if it was outside.
const ODD_IN_SELECT: [&str; 9] = [
    "iframe", "math", "noembed", "noframes", "plaintext", "style", "svg", "title", "xmp",
];

/// Comes first in each file, whatever the page says. The text around what belongs to other sites is
/// the page's own, and may not send any of it away when the file is opened. Frames and videos are still
/// loaded, because their addresses can only have a whole picture in them. See `place_of`.
const RULES: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline' data:; \
    font-src data:; media-src data: http: https:; frame-src http: https:; base-uri 'none'";

/// What the script says about the page.
#[derive(Deserialize)]
struct Said {
    /// What stands in the `<!DOCTYPE>`, if there is one.
    doctype: Option<String>,
    parts: Vec<Part>,
}

/// A part of the file, as the script sends it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Part {
    Text(String),
    Image {
        image: ServoUrl,
    },
    Link {
        link: ServoUrl,
    },
    Rules {
        sheet: Sheet,
    },
}

/// Where a part stands that isn't the page's own text. Each needs its own way to write it.
#[derive(Clone, Copy)]
enum Place {
    Attribute,
    Style,
    /// Nothing but the name is special about a `<style>` in an `<svg>`.
    Foreign,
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
    start: String,
    parts: Vec<Part>,
    /// For each part that isn't a text.
    places: HashMap<usize, Place>,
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
pub(crate) fn start(cx: &mut JSContext, window: &Window, said: &str, answer: Answer) {
    let fail = |answer: Answer| answer.send(Err(JavaScriptEvaluationError::InternalError));
    let Ok(Said { doctype, mut parts }) = serde_json::from_str(said) else {
        return fail(answer);
    };
    let doctype = doctype.filter(|doctype| !doctype.contains(['<', '>']));
    let doctype = doctype.map_or_else(String::new, |it| format!("<!DOCTYPE {it}>\n"));
    let start = format!(
        "{doctype}<meta charset=\"utf-8\">\
        <meta http-equiv=\"Content-Security-Policy\" content=\"{RULES}\">"
    );
    let Some(places) = find_places(cx, window, &start, &parts) else {
        return fail(answer);
    };
    let letters = said.chars().map(u32::from).collect();
    let mut wanted = Vec::new();
    for part in &mut parts {
        match part {
            Part::Text(_) => {},
            Part::Image { image } => wanted.push((image.clone(), Kind::Image)),
            Part::Link { link } => wanted.push((link.clone(), Kind::Style)),
            Part::Rules { sheet } => wanted.extend(sheet.read(&letters)),
        }
    }
    let saving = Arc::new(Mutex::new(Saving {
        answer: Some(answer),
        start,
        parts,
        places,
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

/// Where the parts stand, once the file is read as a browser does it. None if one of them isn't alone in
/// its place. Otherwise the page could make it a part of an address, for example.
fn find_places(
    cx: &mut JSContext,
    window: &Window,
    start: &str,
    parts: &[Part],
) -> Option<HashMap<usize, Place>> {
    // The page can't know it.
    let mark = format!("part{}x", Uuid::new_v4().simple());
    let mut text = start.to_owned();
    let mut missing = 0;
    for (index, part) in parts.iter().enumerate() {
        match part {
            Part::Text(part) => text += part,
            _ => {
                text += &format!("{mark}{index}x");
                missing += 1;
            },
        }
    }
    let text = TrustedHTML::new(cx, DOMString::from(text), window.upcast());
    let parser = DOMParser::new(cx, window, None);
    let text = TrustedHTMLOrString::TrustedHTML(text);
    // Nothing in it loads or runs, and the page doesn't see it.
    let document = parser
        .ParseFromString(cx, text, SupportedType::Text_html)
        .ok()?;

    let mut places = HashMap::new();
    let mut roots = vec![DomRoot::upcast::<Node>(document)];
    while let Some(root) = roots.pop() {
        for node in root.traverse_preorder(ShadowIncluding::Yes) {
            if let Some(template) = node.downcast::<HTMLTemplateElement>() {
                roots.push(DomRoot::upcast(template.Content(cx)));
            }
            let Some(element) = node.downcast::<Element>() else {
                continue;
            };
            // Browsers don't agree on how to read these.
            let name = &**element.local_name();
            let is_in_select = || {
                let mut around = node.ancestors().filter_map(DomRoot::downcast::<Element>);
                around.any(|element| &**element.local_name() == "select")
            };
            if name == "noscript" || ODD_IN_SELECT.contains(&name) && is_in_select() {
                return None;
            }
            for attribute in element.attrs().borrow().iter() {
                let value = &**attribute.value();
                if let Some(index) = value.strip_prefix(&*mark) {
                    let index = place_of(attribute.local_name(), index, parts)?;
                    places.insert(index, Place::Attribute);
                }
            }
            if name == "style" {
                let text = node.child_text_content();
                let text = text.str();
                if let Some(index) = text.strip_prefix(&*mark) {
                    let is_html = *element.namespace() == ns!(html);
                    let place = if is_html { Place::Style } else { Place::Foreign };
                    let index = number(index)?;
                    if !matches!(parts.get(index)?, Part::Link { .. } | Part::Rules { .. }) {
                        return None;
                    }
                    places.insert(index, place);
                }
            }
        }
    }
    (places.len() == missing).then_some(places)
}

/// The number of the part that an attribute has, without the mark before it. None if that isn't all, or
/// if such a part doesn't belong there. The page chooses the text around the addresses in a sheet, so
/// that mustn't become an address itself.
fn place_of(name: &str, rest: &str, parts: &[Part]) -> Option<usize> {
    let index = match name {
        "srcset" => {
            let (index, density) = rest.split_once(' ')?;
            let is_density = |letter: char| letter.is_ascii_alphanumeric() || ".+-".contains(letter);
            number(index).filter(|_| density.chars().all(is_density))?
        },
        _ => number(rest)?,
    };
    let fits = match parts.get(index)? {
        Part::Image { .. } => {
            let addresses = ["background", "href", "poster", "src", "srcset", "xlink:href"];
            addresses.contains(&name)
        },
        Part::Rules { .. } => name == "style",
        Part::Link { .. } | Part::Text(_) => false,
    };
    fits.then_some(index)
}

fn number(rest: &str) -> Option<usize> {
    rest.strip_suffix('x')?.parse().ok()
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
            metadata: None,
            origin_clean: false,
            bytes: Some(Vec::new()),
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
        let mut text = std::mem::take(&mut self.start);
        for (index, part) in self.parts.iter().enumerate() {
            let content = match part {
                Part::Text(part) => {
                    text += part;
                    continue;
                },
                Part::Image { image } => self.address(image, Some(Kind::Image), 0, &mut room),
                Part::Rules { sheet } => self.sheet(sheet, 0, &mut room),
                Part::Link { link } => {
                    let key = (without_fragment(link.clone()), Kind::Style);
                    match self.files.get(&key) {
                        Some(Some(File::Sheet(sheet))) => self.sheet(sheet, 0, &mut room),
                        _ => format!("@import {};", in_sheet(link.as_str())),
                    }
                },
            };
            match self.places[&index] {
                // Nothing in it may end the element.
                Place::Style => text += &content.replace("</", "<\\/"),
                Place::Attribute | Place::Foreign => escape(&content, &mut text),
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

/// Nothing in it may end an attribute, with quotes around it or without.
fn escape(content: &str, text: &mut String) {
    for letter in content.chars() {
        if letter.is_ascii_whitespace() || "&\"'<>`".contains(letter) {
            *text += &format!("&#{};", u32::from(letter));
        } else {
            text.push(letter);
        }
    }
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
    /// None if the server doesn't have it.
    metadata: Option<Metadata>,
    /// The scripts of the page may read it, too.
    origin_clean: bool,
    /// None if it's too large.
    bytes: Option<Vec<u8>>,
}

impl Arriving {
    /// None if it isn't what the page uses it as. It could be something that only the person may see.
    fn file(&mut self, document: &Document) -> Option<File> {
        let (metadata, bytes) = (self.metadata.take()?, self.bytes.take()?);
        let context = match self.key.1 {
            Kind::Style => {
                return is_css(document, &metadata, self.origin_clean, &bytes).then(|| {
                    File::Sheet(Sheet {
                        text: decode(&bytes, metadata.charset.as_deref()),
                        base: metadata.final_url,
                        places: Vec::new(),
                    })
                });
            },
            Kind::Image => LoadContext::Image,
            Kind::Font => LoadContext::Font,
        };
        let kind = metadata.resource_content_type_metadata(context, &bytes);
        // Servers often have the wrong type for a font, but the page may read those anyway.
        (self.key.1 == Kind::Font || kind.type_() == mime::IMAGE).then(|| File::Data {
            kind: kind.essence_str().to_owned(),
            bytes,
        })
    }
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
        self.origin_clean = metadata.cors_status() != CorsStatus::Unsafe;
        let metadata = Metadata::from(metadata);
        self.metadata = Some(metadata).filter(|it| it.status.is_success());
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
        mut self,
        _: &mut JSContext,
        global: &GlobalScope,
        _: RequestId,
        response: Result<(), NetworkError>,
        _: ResourceFetchTiming,
    ) {
        let document = global.as_window().Document();
        let mut file = self.file(&document).filter(|_| response.is_ok());
        let mut wanted = Vec::new();
        {
            let mut saving = lock(&self.saving);
            saving.arriving -= 1;
            if saving.answer.is_none() {
                return;
            }
            if let Some(File::Sheet(sheet)) = &mut file {
                wanted = sheet.read(&saving.letters);
            }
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
