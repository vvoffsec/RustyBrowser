/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Asks the browser about each request, before it goes to the cache or to a server. The browser
//! doesn't want some of them, such as those for ads and trackers. This is for every address on the
//! way, so also for those that a server sends a request on to.
//!
//! Some players get a list of the ads to show together with the video. The browser names the fields
//! of these lists, and the answer arrives with other names, so the player finds no ads.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

use bytes::{Bytes, BytesMut};
use http::HeaderMap;
use http::header::CONTENT_TYPE;
use net_traits::pub_domains::Site;
use net_traits::request::{Destination, Origin, Request, RequestMode};
use servo_base::id::WebViewId;
use url::{Host, Url};

pub struct Load<'a> {
    pub tab: Option<WebViewId>,
    /// The registered domain or the address of the server that the main page of the tab is from. There
    /// is none for pages without a site.
    pub top_site: Option<&'a Host>,
    /// The server that the page or the frame which asks is from.
    pub from: Option<&'a Host>,
    pub url: &'a Url,
    pub destination: Destination,
    pub is_web_socket: bool,
}

/// A style sheet that hides ads.
#[derive(Default)]
pub struct Style {
    pub rules: String,
    /// There are more for some classes and ids, so the page has to say which ones it has.
    pub needs_names: bool,
}

/// Comes later, because a server has to be asked.
pub type Later = Pin<Box<dyn Future<Output = bool> + Send>>;

pub trait Blocker: Send + Sync {
    /// Whether a page may be dangerous. Nothing if it clearly isn't. With a `tab`, it's the page of that
    /// one, and the person is warned. Without, it's for a frame.
    fn is_dangerous(&self, tab: Option<WebViewId>, page: &Url) -> Option<Later>;

    /// Has to be quick, because it holds up a thread of the network code.
    fn blocks(&self, load: &Load) -> bool;

    /// The names of the JSON fields that the page must not find in the answer. Has to be quick, too.
    fn hidden_fields(&self, load: &Load) -> &'static [&'static str];

    /// What to hide in a page or a frame. Without `names`, it's for the start of the page. After that,
    /// `names` are the classes and ids that are new in it, each with its `.` or `#` in front.
    fn style(&self, top_site: Option<&Host>, page: &Url, names: Option<&[String]>) -> Style;
}

static BLOCKER: OnceLock<&'static dyn Blocker> = OnceLock::new();

/// Call it once, before Servo starts. Without it, nothing is blocked.
pub fn block_with(blocker: &'static dyn Blocker) {
    let _ = BLOCKER.set(blocker);
}

/// [`Blocker::style`], for the code that passes it on to a page.
pub fn style(top_site: Option<&Host>, page: &Url, names: Option<&[String]>) -> Style {
    let blocker = BLOCKER.get();
    blocker.map_or_else(Style::default, |it| it.style(top_site, page, names))
}

pub(crate) fn blocks(request: &Request) -> bool {
    ask(request, |blocker, load| blocker.blocks(load)).unwrap_or(false)
}

/// Only for the pages of tabs and frames, not for what is in them. A file that is saved can come from
/// both.
pub(crate) async fn is_dangerous(request: &Request) -> bool {
    let answer = BLOCKER
        .get()
        .zip(request.target_webview_id)
        .and_then(|(blocker, tab)| {
            let tab = match request.destination {
                Destination::Document => Some(tab),
                Destination::Frame | Destination::IFrame => None,
                _ => return None,
            };
            blocker.is_dangerous(tab, request.current_url().as_url())
        });
    match answer {
        Some(answer) => answer.await,
        None => false,
    }
}

/// Nothing if the browser has no say in this request.
fn ask<T>(request: &Request, question: impl FnOnce(&dyn Blocker, &Load) -> T) -> Option<T> {
    let blocker = BLOCKER.get()?;
    let url = request.current_url();
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // The checkpoint sets this for every page, which has no say in it. Without it, the browser itself
    // asks.
    let partition = (request.client.as_ref()).and_then(|it| it.network_partition_key.as_ref());
    let top_site = match partition? {
        Site::Tuple { host, .. } => Some(host),
        Site::Opaque(_) => None,
    };
    let from = match &request.origin {
        Origin::Origin(origin) => origin.host(),
        Origin::Client => None,
    };
    let load = Load {
        tab: request.target_webview_id,
        top_site,
        from: from.or(top_site),
        url: url.as_url(),
        destination: request.destination,
        // Its address has been changed to `http` or `https` by now.
        is_web_socket: matches!(request.mode, RequestMode::WebSocket { .. }),
    };
    Some(question(*blocker, &load))
}

/// Renames fields in an answer while it arrives. Its length stays the same, and nothing waits. Texts
/// that start with such a name change too.
pub(crate) struct Renamer {
    /// Each with how much of it, and of the quotation mark before it, was at the end of what arrived.
    fields: Vec<(&'static [u8], usize)>,
}

impl Renamer {
    pub(crate) fn new(request: &Request, headers: &HeaderMap) -> Self {
        // Programs that read these fields stay as they are.
        let kind = headers.get(CONTENT_TYPE).map_or(&[][..], |it| it.as_bytes());
        let has_data = [&b"application/json"[..], b"text/html"]
            .iter()
            .any(|it| kind.get(..it.len()).is_some_and(|kind| kind.eq_ignore_ascii_case(it)));
        let names = has_data.then(|| ask(request, |blocker, load| blocker.hidden_fields(load)));
        let names = names.flatten().unwrap_or_default();
        Self {
            fields: names.iter().map(|name| (name.as_bytes(), 0)).collect(),
        }
    }

    pub(crate) fn rename(&mut self, chunk: Bytes) -> Bytes {
        let mut ends = vec![];
        for (name, found) in &mut self.fields {
            for (at, &byte) in chunk.iter().enumerate() {
                *found = match *found {
                    _ if byte == b'"' => 1,
                    0 => 0,
                    length if name[length - 1] != byte => 0,
                    length if length == name.len() => {
                        ends.push(at);
                        0
                    },
                    length => length + 1,
                };
            }
        }
        if ends.is_empty() {
            return chunk;
        }
        let mut chunk = BytesMut::from(chunk);
        for at in ends {
            chunk[at] = b'_';
        }
        chunk.freeze()
    }
}
