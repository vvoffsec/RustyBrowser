/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Keeps people signed in while the browser is closed. The cookies of each registrable domain come
//! back from a place that the browser provides, right before the first page of it opens in a tab.
//!
//! All of this is about the cookies of normal browsing. Those of private browsing never leave the
//! memory.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use cookie::{Cookie, SameSite};
use net_traits::CookieSource;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use servo_url::ServoUrl;
use time::OffsetDateTime;
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use zeroize::Zeroizing;

use crate::cookie::ServoCookie;
use crate::cookie_storage::{CookieStorage, evict_one_cookie, is_hidden_by, reg_host};
use crate::http_loader::is_name_too_long;

/// Where sign-ins are kept while the browser is closed.
pub trait SignIns: Send + Sync {
    /// The cookies of a registrable domain, as [`changes`] gave them out. May ask the person, and
    /// block for minutes. There is one such call at a time. Without `may_ask`, it's
    /// quick once the place has started, and takes the same time whether something is saved or not,
    /// unless the sign-ins are open.
    fn load(&self, domain: &str, may_ask: bool) -> Load;
}

pub enum Load {
    /// Surely nothing is saved for it.
    Nothing,
    Saved(Zeroizing<Vec<u8>>),
    /// There may be something, but it can't be read now, such as because the person said no. The next
    /// page tries again.
    Locked,
}

pub struct Change {
    pub domain: String,
    /// `None` means that what is saved has to be removed.
    pub cookies: Option<Zeroizing<Vec<u8>>>,
}

static PLACE: OnceLock<Arc<dyn SignIns>> = OnceLock::new();

/// The cookies of normal browsing. They stay here after Servo has shut down, for the last save.
static JAR: OnceLock<Arc<RwLock<CookieStorage>>> = OnceLock::new();

/// Whoever loads holds this. A question can hold up a thread for minutes, and looking up the
/// addresses of servers needs some of the same threads.
static LOADING: Mutex<()> = Mutex::const_new(());

/// The longest time that a cookie can last, as in `ServoCookie::new_wrapped`. Not every time that
/// can be read is one that a cookie can have.
const LONGEST: Duration = Duration::from_secs(34_560_000);

/// Call it once, before Servo starts. Without it, nothing is ever kept.
pub fn keep_in(place: Arc<dyn SignIns>) {
    let _ = PLACE.set(place);
}

/// What has to be saved since the last call. This also works after Servo has shut down.
pub fn changes() -> Vec<Change> {
    let Some(jar) = JAR.get() else {
        return vec![];
    };
    let mut jar = jar.write();
    let CookieStorage {
        domains: Some(domains),
        cookies_map,
        ..
    } = &mut *jar
    else {
        return vec![];
    };
    let mut changes = vec![];
    for (domain, known) in domains {
        if !known.is_settled || !std::mem::take(&mut known.may_have_changed) {
            continue;
        }
        let cookies = cookies_map.get(domain).and_then(|cookies| encode(cookies));
        let now = cookies.as_ref().map(|cookies| hash(cookies));
        if std::mem::replace(&mut known.saved, now) != now {
            changes.push(Change {
                domain: domain.clone(),
                cookies,
            });
        }
    }
    changes
}

/// For changes that couldn't be saved: the next call of [`changes`] has these domains again.
pub fn not_saved(domains: impl IntoIterator<Item = String>) {
    let Some(jar) = JAR.get() else {
        return;
    };
    let mut jar = jar.write();
    for domain in domains {
        if let Some(known) = jar.domain(&domain) {
            known.may_have_changed = true;
            // Nobody knows what is saved now, so it has to be saved or removed again in any case.
            known.saved = Some(0);
        }
    }
}

/// Removes the cookies of this registrable domain, or all. Those that are still saved count as removed
/// too, so they don't come back, and the next call of [`changes`] says so.
pub fn forget(domain: Option<&str>) {
    let Some(jar) = JAR.get() else {
        return;
    };
    let mut jar = jar.write();
    match domain {
        Some(domain) => {
            jar.cookies_map.remove(domain);
            // It may not be known yet.
            jar.domain(domain);
        },
        None => jar.cookies_map.clear(),
    }
    for (name, known) in jar.domains.iter_mut().flatten() {
        if domain.is_none_or(|domain| domain == name) {
            *known = Domain {
                is_settled: true,
                came_back: false,
                may_have_changed: true,
                saved: Some(0),
            };
        }
    }
}

/// What is known about the sign-in of a registrable domain.
#[derive(Clone, Debug, Default)]
pub(crate) struct Domain {
    /// What was saved is among the cookies now. Until then, half of the cookies could replace it.
    is_settled: bool,
    /// Cookies were saved, and they are better than those for a stranger.
    came_back: bool,
    may_have_changed: bool,
    /// A hash of what is saved, if anything is.
    saved: Option<u64>,
}

/// Makes this the cookies of normal browsing.
pub(crate) fn keep(mut jar: CookieStorage) -> Arc<RwLock<CookieStorage>> {
    jar.domains = PLACE.get().map(|_| HashMap::new());
    let jar = Arc::new(RwLock::new(jar));
    let _ = JAR.set(jar.clone());
    jar
}

/// Has to come before every page of a tab. It waits until the cookies that were saved for the
/// address are there, or can't be had now. Everything else on a page takes those that are there.
///
/// Only a page that the person chose is worth a question. Another page can lead the tab somewhere
/// and stay open itself, and would see at which websites it has to wait.
///
/// It can be dropped at any time. A question that is open stays open then, and the answer counts.
pub(crate) async fn settle(jar: &Arc<RwLock<CookieStorage>>, url: &ServoUrl, is_chosen: bool) {
    if jar.read().is_settled(url) {
        return;
    }
    let turn = if is_chosen {
        Some(LOADING.lock().await)
    } else {
        // It doesn't wait for the question about another one either.
        None
    };
    // Another page may have settled it meanwhile.
    if jar.read().is_settled(url) {
        return;
    }
    let jar = jar.clone();
    let domain = reg_host(url.host_str().unwrap_or(""));
    let load = spawn_blocking(move || {
        let _turn = turn;
        if let Some(place) = PLACE.get() {
            let load = place.load(&domain, is_chosen);
            jar.write().join(&domain, load);
        }
    });
    let _ = load.await;
}

/// Nothing is kept for the address of a computer. Anybody can have endless ones, each would count as
/// a website of its own, and they would fill up the place. Many of them also belong to another
/// computer in the next network.
fn is_kept(domain: &str) -> bool {
    domain.parse::<IpAddr>().is_err()
}

/// Whether one of them replaces the other. A subdomain can set a cookie for the whole domain, but
/// never the one that is for the main host alone.
pub(crate) fn is_same(one: &ServoCookie, other: &ServoCookie) -> bool {
    one.cookie.name() == other.cookie.name() &&
        one.cookie.domain() == other.cookie.domain() &&
        one.cookie.path() == other.cookie.path() &&
        one.host_only == other.host_only
}

impl CookieStorage {
    /// `None` if nothing of it is kept.
    fn domain(&mut self, domain: &str) -> Option<&mut Domain> {
        let domains = self.domains.as_mut().filter(|_| is_kept(domain))?;
        Some(domains.entry(domain.into()).or_default())
    }

    /// Something other than the time of the last use may be different.
    pub(crate) fn mark(&mut self, domain: &str) {
        if let Some(known) = self.domain(domain) {
            known.may_have_changed = true;
        }
    }

    pub(crate) fn is_settled(&self, url: &ServoUrl) -> bool {
        let Some(domains) = &self.domains else {
            return true;
        };
        let domain = reg_host(url.host_str().unwrap_or(""));
        !is_kept(&domain) || domains.get(&domain).is_some_and(|known| known.is_settled)
    }

    /// Whether this would replace a cookie of somebody who was signed in before. The answer to a
    /// request that went out without the saved cookies must not do that.
    pub(crate) fn came_back(&mut self, new: &ServoCookie) -> bool {
        let domain = reg_host(new.cookie.domain().unwrap_or(""));
        self.domain(&domain).is_some_and(|known| known.came_back) &&
            self.cookies_map
                .get(&domain)
                .is_some_and(|cookies| cookies.iter().any(|old| is_same(old, new)))
    }

    /// Adds what was saved to the cookies that came meanwhile.
    fn join(&mut self, domain: &str, load: Load) {
        let Some(known) = self.domain(domain) else {
            return;
        };
        // Another page was faster, and what has changed since then counts.
        if known.is_settled {
            return;
        }
        let saved = match load {
            Load::Nothing => {
                known.is_settled = true;
                return;
            },
            Load::Saved(saved) => saved,
            Load::Locked => return,
        };
        known.is_settled = true;
        known.may_have_changed = true;
        known.saved = Some(hash(&saved));
        known.came_back = true;

        let cookies = self.cookies_map.entry(domain.into()).or_default();
        let all_saved = decode(&saved, domain);
        // Somebody in the same network can set such a cookie, and the website would take it for a
        // saved one. It's too late for the check that comes with new cookies.
        cookies.retain(|new| !all_saved.iter().any(|saved| is_hidden_by(saved, new)));
        for saved in all_saved {
            match cookies.iter_mut().find(|new| is_same(new, &saved)) {
                // The site gave the new one to somebody it didn't know. If the person has signed in
                // again meanwhile, they are still signed in.
                Some(new) => *new = saved,
                None => cookies.push(saved),
            }
        }
        while cookies.len() > self.max_per_host {
            evict_one_cookie(true, cookies);
        }
    }
}

/// A cookie as it's saved. Its text form would make some cookies `Secure` that aren't, and leave
/// copies in the memory.
#[derive(Deserialize, Serialize)]
struct SavedCookie<'a> {
    name: &'a str,
    value: &'a str,
    domain: &'a str,
    path: &'a str,
    host_only: bool,
    secure: Option<bool>,
    http_only: Option<bool>,
    partitioned: Option<bool>,
    /// The place in `SAME_SITE`.
    same_site: Option<usize>,
    created: SystemTime,
    expires: SystemTime,
}

const SAME_SITE: [SameSite; 3] = [SameSite::Strict, SameSite::Lax, SameSite::None];

/// The cookies with an expiry date, if they are worth keeping. Nearly all sign-ins have one that
/// scripts can't see, and the banners and counters that scripts set don't.
fn encode(cookies: &[ServoCookie]) -> Option<Zeroizing<Vec<u8>>> {
    let now = SystemTime::now();
    let mut saved = vec![];
    for ServoCookie {
        cookie,
        host_only,
        creation_time,
        expiry_time,
        ..
    } in cookies
    {
        let Some(expires) = expiry_time.filter(|time| *time > now) else {
            continue;
        };
        saved.push(SavedCookie {
            name: cookie.name(),
            value: cookie.value(),
            domain: cookie.domain().unwrap_or_default(),
            path: cookie.path().unwrap_or_default(),
            host_only: *host_only,
            secure: cookie.secure(),
            http_only: cookie.http_only(),
            partitioned: cookie.partitioned(),
            same_site: SAME_SITE
                .iter()
                .position(|kind| Some(*kind) == cookie.same_site()),
            created: *creation_time,
            expires,
        });
    }
    if !saved.iter().any(|cookie| cookie.http_only == Some(true)) {
        return None;
    }
    // Setting a cookie again changes its place, but nothing that has to be saved.
    saved.sort_unstable_by_key(|cookie| (cookie.domain, cookie.path, cookie.name, cookie.host_only));

    // The size comes first, because a buffer that grows leaves cookies behind.
    let size = postcard::experimental::serialized_size(&saved).ok()?;
    let mut bytes = Zeroizing::new(vec![0; size]);
    postcard::to_slice(&saved, &mut bytes).ok()?;
    Some(bytes)
}

/// Those of the saved cookies that are for `domain` and haven't expired. Nothing if the bytes make
/// no sense.
fn decode(bytes: &[u8], domain: &str) -> Vec<ServoCookie> {
    let Ok((saved, [])) = postcard::take_from_bytes::<Vec<SavedCookie>>(bytes) else {
        return vec![];
    };
    let now = SystemTime::now();
    saved
        .into_iter()
        .filter_map(|cookie| restore(cookie, now))
        .filter(|cookie| reg_host(cookie.cookie.domain().unwrap_or("")) == domain)
        .collect()
}

/// The same rules decide as for a cookie that the website sets now.
fn restore(saved: SavedCookie, now: SystemTime) -> Option<ServoCookie> {
    let is_valid = |text: &str| ServoCookie::is_valid_name_or_value(text.as_bytes());
    if saved.expires <= now ||
        is_name_too_long(saved.domain) ||
        !is_valid(saved.name) ||
        !is_valid(saved.value)
    {
        return None;
    }
    let mut cookie = Cookie::new(saved.name.to_owned(), saved.value.to_owned());
    if !saved.host_only {
        cookie.set_domain(saved.domain.to_owned());
    }
    cookie.set_path(saved.path.to_owned());
    cookie.set_secure(saved.secure);
    cookie.set_http_only(saved.http_only);
    cookie.set_partitioned(saved.partitioned);
    let same_site = saved.same_site.and_then(|kind| SAME_SITE.get(kind));
    cookie.set_same_site(same_site.copied());
    cookie.set_expires(OffsetDateTime::from(saved.expires.min(now + LONGEST)));

    let address = ServoUrl::parse(&format!("https://{}/", saved.domain)).ok()?;
    let mut cookie = ServoCookie::new_wrapped(cookie, &address, CookieSource::HTTP)?;
    cookie.creation_time = saved.created.min(now);
    Some(cookie)
}

fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}
