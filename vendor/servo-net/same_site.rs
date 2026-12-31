/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which cookies go along with a request, by their `SameSite` attribute:
//! <https://www.ietf.org/archive/id/draft-ietf-httpbis-rfc6265bis-20.html#name-same-site-and-cross-site-re>.
//! The checkpoint of `servo-constellation` fills in who asks and in which tab.

use std::sync::LazyLock;
use std::time::Duration;

use cookie::{Cookie, SameSite};
use net_traits::pub_domains::{Site, is_same_site, registered_domain_name};
use net_traits::request::{Destination, NetworkPartitionKey, Origin, Request, RequestMode};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::cookie::ServoCookie;

/// The origin of page loads for which the person has typed or picked the address. It never leaves
/// this process, so no page can use it.
pub static PERSON: LazyLock<ImmutableOrigin> = LazyLock::new(ImmutableOrigin::new_opaque);

/// The scheme in the part of the web cache for frames that another website than that of the main
/// page is around.
pub const APART: &str = "apart";

/// The checkpoint gives this fragment to the address if a script asks in a tab of another website.
/// Then it neither sees nor changes most cookies.
pub const IN_OTHER_SITE: &str = "in-other-site";

/// After a sign-in at another website, its page often sends a form back, and the website needs the
/// cookie from right before that. So a cookie that doesn't say anything goes along for this long, as
/// in Chrome.
const TIME_FOR_FORMS: Duration = Duration::from_secs(120);

/// Where a request comes from, seen from the website that it's for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Asker {
    /// The website itself in its own tab, or the person.
    Own,
    /// A link of another website opens a page in a tab.
    Link,
    /// The same, but it can change something there.
    Form,
    /// A part of another website's page, such as a picture or a frame.
    Other,
}

impl Asker {
    pub fn of(request: &Request) -> Self {
        let mut address = request.current_url();
        let _ = match address.scheme() {
            "ws" => address.as_mut_url().set_scheme("http"),
            "wss" => address.as_mut_url().set_scheme("https"),
            _ => Ok(()),
        };
        let is_from_there = |origin: &Origin| matches!(origin, Origin::Origin(origin) if is_same_site(origin, &address.origin()));
        if request.mode == RequestMode::Navigate && request.destination == Destination::Document {
            return if is_by_person(request) || is_from_there(&request.origin) {
                Self::Own
            } else if request.method.is_safe() {
                Self::Link
            } else {
                Self::Form
            };
        }
        let Some(client) = &request.client else {
            return Self::Other;
        };
        // That of a request changes when it's sent on.
        let asks = if request.mode == RequestMode::Navigate {
            &request.origin
        } else {
            &client.origin
        };
        if is_from_there(asks) && is_in_tab_of(&client.network_partition_key, &address) {
            Self::Own
        } else {
            Self::Other
        }
    }

    /// For scripts that ask with this address.
    pub(crate) fn of_script(address: &ServoUrl) -> Self {
        if address.fragment() == Some(IN_OTHER_SITE) {
            Self::Other
        } else {
            Self::Own
        }
    }

    pub(crate) fn gets(self, cookie: &ServoCookie) -> bool {
        match cookie.cookie.same_site() {
            Some(SameSite::None) => true,
            Some(SameSite::Strict) => self == Self::Own,
            Some(SameSite::Lax) => matches!(self, Self::Own | Self::Link),
            None => match self {
                Self::Own | Self::Link => true,
                Self::Form => (cookie.creation_time.elapsed())
                    .is_ok_and(|age| age < TIME_FOR_FORMS),
                Self::Other => false,
            },
        }
    }

    /// Whether the answer, or the script, can set this cookie.
    pub(crate) fn may_set(self, cookie: &Cookie) -> bool {
        self != Self::Other || cookie.same_site() == Some(SameSite::None)
    }
}

pub(crate) fn is_by_person(request: &Request) -> bool {
    matches!(&request.origin, Origin::Origin(origin) if *origin == *PERSON)
}

fn is_in_tab_of(tab: &NetworkPartitionKey, address: &ServoUrl) -> bool {
    // shortcut: the scheme of the main page isn't known here, so a frame with encryption in a page
    // of the same website without it counts as the website's own
    matches!(tab, Some(Site::Tuple { scheme, host })
        if scheme != APART && registered_domain_name(address).as_ref() == Some(host))
}
