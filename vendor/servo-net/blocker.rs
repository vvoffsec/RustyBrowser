/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Asks the browser about each request, before it goes to the cache or to a server. The browser
//! doesn't want some of them, such as those for ads and trackers. This is for every address on the
//! way, so also for those that a server sends a request on to.

use std::sync::OnceLock;

use net_traits::pub_domains::Site;
use net_traits::request::{Destination, Origin, Request};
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

pub trait Blocker: Send + Sync {
    /// Has to be quick, because it holds up a thread of the network code.
    fn blocks(&self, load: &Load) -> bool;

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
    let Some(blocker) = BLOCKER.get() else {
        return false;
    };
    let url = request.current_url();
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    // The checkpoint sets this for every page, which has no say in it. Without it, the browser itself
    // asks.
    let partition = (request.client.as_ref()).and_then(|it| it.network_partition_key.as_ref());
    let top_site = match partition {
        Some(Site::Tuple { host, .. }) => Some(host),
        Some(Site::Opaque(_)) => None,
        None => return false,
    };
    let from = match &request.origin {
        Origin::Origin(origin) => origin.host(),
        Origin::Client => None,
    };
    blocker.blocks(&Load {
        tab: request.target_webview_id,
        top_site,
        from: from.or(top_site),
        url: url.as_url(),
        destination: request.destination,
        is_web_socket: matches!(url.scheme(), "ws" | "wss"),
    })
}
