//! Warns about websites that Google takes for dangerous. See `docs/dangers.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use aws_lc_rs::digest::{SHA256, digest};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use http_body_util::{BodyExt, Empty, Limited};
use net::blocker::Later;
use net::connector::{
    CACertificates, CertificateErrorOverrideManager, ServoClient, create_http_client,
    create_tls_config,
};
use rustybrowser_vault::data_folder;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use servo::WebViewId;
use tokio::runtime::{Builder, Runtime};
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

use crate::app::log;
use lists::{List, NAMES, Update};

mod addresses;
mod lists;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const GOOGLE: &str = "https://safebrowsing.googleapis.com";

/// From whoever builds the browser. Without it, nobody is warned. Everybody can find it in the program,
/// so it must not be good for anything else.
const KEY: Option<&str> = option_env!("SAFE_BROWSING_KEY");

/// A page waits this long for Google. After that it opens, as when Google can't be reached.
const LONGEST_CHECK: Duration = Duration::from_secs(3);
const LONGEST_UPDATE: Duration = Duration::from_secs(120);

/// In bytes. Three full lists fit in it.
const LARGEST_ANSWER: usize = 64 << 20;

/// After an update that failed, and twice as long after each one more.
const FIRST_WAIT: Duration = Duration::from_secs(5 * 60);
const LONGEST_WAIT: Duration = Duration::from_secs(4 * 60 * 60);
/// Google can have more to send right away, but not without an end.
const SHORTEST_WAIT: Duration = Duration::from_secs(10);
/// How new the lists on the disk have to be so that a start leaves them alone.
const FRESH: Duration = Duration::from_secs(30 * 60);

/// How many answers of Google are kept.
const MOST_ANSWERS: usize = 10_000;
const LONGEST_ANSWER: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Phishing,
    Malware,
    UnwantedPrograms,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Danger {
    /// The name or number of the server.
    pub host: String,
    pub kind: Kind,
}

type Hash = [u8; 32];

/// Where the lists come from.
struct Source {
    address: String,
    key: String,
    runtime: Runtime,
    client: ServoClient,
}

struct State {
    /// Whether the lists have been read, or the person doesn't want any.
    is_ready: bool,
    updates: Option<JoinHandle<()>>,
    lists: BTreeMap<&'static str, List>,
    /// What Google has said about hashes that begin like this, and until when that counts.
    answers: BTreeMap<u32, (Instant, Vec<(Hash, Kind)>)>,
    /// The pages that didn't open, by their tab.
    found: BTreeMap<WebViewId, Danger>,
    /// The servers that the person wants to see anyway, until the browser closes.
    accepted: BTreeSet<String>,
}

pub struct Dangers {
    source: OnceLock<Option<Source>>,
    state: Mutex<State>,
}

pub static DANGERS: Dangers = Dangers {
    source: OnceLock::new(),
    state: Mutex::new(State {
        is_ready: false,
        updates: None,
        lists: BTreeMap::new(),
        answers: BTreeMap::new(),
        found: BTreeMap::new(),
        accepted: BTreeSet::new(),
    }),
};

/// The tests have their own server.
fn address_and_key() -> Option<(String, String)> {
    if cfg!(debug_assertions)
        && let Ok(address) = std::env::var("TEST_SAFE_BROWSING")
    {
        return Some((address, "test".into()));
    }
    // Pasting easily adds an empty line.
    let key = KEY.map(str::trim).filter(|key| !key.is_empty())?;
    Some((GOOGLE.into(), key.into()))
}

/// Whether this browser can warn at all.
pub fn is_there() -> bool {
    address_and_key().is_some()
}

impl Dangers {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn source(&self) -> Option<&Source> {
        let source = self.source.get_or_init(|| {
            let (address, key) = address_and_key()?;
            // Pages can keep all threads of Servo's busy.
            let mut runtime = Builder::new_multi_thread();
            let runtime = runtime.worker_threads(1).enable_all().build();
            let certificates = CertificateErrorOverrideManager::new();
            let tls = create_tls_config(CACertificates::Default, false, certificates);
            Some(Source {
                address,
                key,
                runtime: runtime.ok()?,
                client: create_http_client(tls),
            })
        });
        source.as_ref()
    }

    /// Begins or stops to get the lists. Without them, no page is checked.
    pub fn switch(&'static self, is_on: bool) {
        let mut state = self.state();
        state.is_ready |= !is_on;
        if is_on == state.updates.is_some() {
            return;
        }
        if let Some(updates) = state.updates.take() {
            updates.abort();
            state.lists.clear();
            state.found.clear();
        } else if let Some(source) = self.source() {
            state.updates = Some(source.runtime.spawn(self.keep_up_to_date(source)));
        }
    }

    async fn keep_up_to_date(&'static self, source: &'static Source) {
        let folder = data_folder::local().map(|it| it.join("RustyBrowser").join("Dangers"));
        let mut lists = BTreeMap::new();
        let mut age = Some(Duration::ZERO);
        for name in NAMES {
            let path = folder.as_ref().map(|folder| folder.join(name));
            let list = path.as_ref().and_then(|path| List::read(path));
            let changed = path.and_then(|path| path.metadata().ok()?.modified().ok());
            let own = changed.and_then(|time| SystemTime::now().duration_since(time).ok());
            age = age
                .zip(own.filter(|_| list.is_some()))
                .map(|(age, own)| age.max(own));
            lists.insert(name, list.unwrap_or_default());
        }
        {
            let mut state = self.state();
            state.lists = lists;
            state.is_ready = true;
        }
        // Another window, or this browser before its last start, may just have done it.
        if let Some(rest) = age.and_then(|age| FRESH.checked_sub(age)) {
            tokio::time::sleep(rest).await;
        }
        let mut wait_after_error = FIRST_WAIT;
        loop {
            let wait = match self.update(source, folder.as_ref()).await {
                Ok(wait) => {
                    wait_after_error = FIRST_WAIT;
                    wait.max(SHORTEST_WAIT)
                }
                Err(error) => {
                    log(&format!(
                        "The lists of dangerous websites stay old: {error}"
                    ));
                    let wait = wait_after_error;
                    wait_after_error = (wait * 2).min(LONGEST_WAIT);
                    wait
                }
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// Returns how long Google wants us to wait before the next one.
    async fn update(&self, source: &Source, folder: Option<&PathBuf>) -> Result<Duration> {
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "camelCase", default)]
        struct Answer {
            hash_lists: Vec<Update>,
        }

        let mut asked = vec![(
            "sizeConstraints.maxDatabaseEntries",
            lists::MOST.to_string(),
        )];
        for (name, list) in &self.state().lists {
            asked.push(("names", name.to_string()));
            if !list.version.is_empty() {
                asked.push(("version", BASE64_STANDARD.encode(&list.version)));
            }
        }
        let load = source.ask::<Answer>("hashLists:batchGet", &asked);
        let answer = tokio::time::timeout(LONGEST_UPDATE, load).await??;
        let mut wait = LONGEST_WAIT;
        for update in answer.hash_lists {
            let name = NAMES.into_iter().find(|name| *name == update.name);
            let name = name.ok_or("there's a list that nobody asked for")?;
            wait = wait.min(duration(&update.minimum_wait_duration));
            // Pages and the window don't wait for the work.
            let mut list = self.state().lists.get(name).cloned().unwrap_or_default();
            let changed = list.change(update);
            if changed.is_ok()
                && let Some(folder) = folder
            {
                let written = std::fs::create_dir_all(folder);
                if let Err(error) = written.and_then(|()| list.write(&folder.join(name))) {
                    log(&format!("A list of dangerous websites isn't kept: {error}"));
                }
            }
            self.state().lists.insert(name, list);
            changed?;
        }
        Ok(wait)
    }

    /// Whether this page may open. Nothing if it's in none of the lists. The person is warned if it's
    /// the page of a `tab`, and not that of a frame.
    pub fn check(&'static self, tab: Option<WebViewId>, page: &Url) -> Option<Later> {
        let source = self.source()?;
        let mut state = self.state();
        if let Some(tab) = tab {
            state.found.remove(&tab);
        }
        let is_off = state.is_ready && state.updates.is_none();
        if is_off || !matches!(page.scheme(), "http" | "https") {
            return None;
        }
        if state.is_ready {
            drop(state);
            return self.look_up(source, tab, page);
        }
        drop(state);
        // The browser has just started, and the lists come from the disk in a moment.
        let page = page.clone();
        Some(Box::pin(async move {
            let end = Instant::now() + LONGEST_CHECK;
            while !self.state().is_ready && Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            match self.look_up(source, tab, &page) {
                Some(answer) => answer.await,
                None => false,
            }
        }))
    }

    fn look_up(
        &'static self,
        source: &'static Source,
        tab: Option<WebViewId>,
        page: &Url,
    ) -> Option<Later> {
        let host = page.host_str()?.to_owned();
        // Not while others wait, because an address can be very long.
        let names = addresses::names(page);
        let hashes: Vec<Hash> = (names.iter())
            .map(|name| digest(&SHA256, name.as_bytes()))
            .map(|hash| hash.as_ref().try_into().expect("a SHA-256 is that long"))
            .collect();
        let mut state = self.state();
        if state.updates.is_none() || state.accepted.contains(&host) {
            return None;
        }
        let now = Instant::now();
        let mut unknown = BTreeSet::new();
        for start in hashes.iter().map(start) {
            match state.answers.get(&start) {
                Some((end, known)) if *end > now => {
                    if let Some(kind) = kind_of(known, &hashes) {
                        if let Some(tab) = tab {
                            state.found.insert(tab, Danger { host, kind });
                        }
                        return Some(Box::pin(async { true }));
                    }
                }
                _ if state.lists.values().any(|list| list.has(start)) => {
                    unknown.insert(start);
                }
                _ => {}
            }
        }
        if unknown.is_empty() {
            return None;
        }
        drop(state);
        // It ends with the load.
        let mut search = JoinSet::new();
        let ask = async move {
            let search = self.search(source, unknown, &hashes);
            let kind = match tokio::time::timeout(LONGEST_CHECK, search).await {
                Ok(Ok(kind)) => kind?,
                Ok(Err(error)) => {
                    log(&format!(
                        "Google doesn't say whether a page is dangerous: {error}"
                    ));
                    return None;
                }
                Err(_) => return None,
            };
            Some(Danger { host, kind })
        };
        search.spawn_on(ask, source.runtime.handle());
        Some(Box::pin(async move {
            let danger = search.join_next().await.and_then(|it| it.ok().flatten());
            let is_dangerous = danger.is_some();
            if let Some((tab, danger)) = tab.zip(danger) {
                self.state().found.insert(tab, danger);
            }
            is_dangerous
        }))
    }

    async fn search(
        &self,
        source: &Source,
        starts: BTreeSet<u32>,
        hashes: &[Hash],
    ) -> Result<Option<Kind>> {
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "camelCase", default)]
        struct Answer {
            full_hashes: Vec<FullHash>,
            cache_duration: String,
        }

        let asked: Vec<_> = (starts.iter())
            .map(|it| ("hashPrefixes", BASE64_STANDARD.encode(it.to_be_bytes())))
            .collect();
        let answer = source.ask::<Answer>("hashes:search", &asked).await?;
        let known: Vec<_> = (answer.full_hashes.into_iter())
            .filter_map(|it| Some((it.full_hash.as_slice().try_into().ok()?, it.kind()?)))
            .collect();
        let kind = kind_of(&known, hashes);
        let now = Instant::now();
        let end = now + duration(&answer.cache_duration).min(LONGEST_ANSWER);
        let mut state = self.state();
        if state.answers.len() > MOST_ANSWERS {
            state.answers.clear();
        }
        for first in starts {
            let own = known.iter().filter(|(hash, _)| start(hash) == first);
            state.answers.insert(first, (end, own.copied().collect()));
        }
        Ok(kind)
    }

    /// Why the last page of this tab didn't open.
    pub fn found(&self, tab: WebViewId) -> Option<Danger> {
        self.state().found.get(&tab).cloned()
    }

    /// The person goes elsewhere.
    pub fn forget(&self, tab: WebViewId) {
        self.state().found.remove(&tab);
    }

    /// The person wants to see this website anyway.
    pub fn accept(&self, host: String) {
        self.state().accepted.insert(host);
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct FullHash {
    #[serde(deserialize_with = "lists::bytes")]
    full_hash: Vec<u8>,
    full_hash_details: Vec<Detail>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Detail {
    threat_type: String,
    attributes: Vec<String>,
}

impl FullHash {
    fn kind(&self) -> Option<Kind> {
        // Nothing else than pages and frames is looked up, and for Google, both are frames. What has
        // another attribute isn't meant for warnings, or nobody knows what it means yet.
        let mut details = self.full_hash_details.iter();
        details.find_map(|detail| match detail.threat_type.as_str() {
            _ if detail.attributes.iter().any(|it| it != "FRAME_ONLY") => None,
            "SOCIAL_ENGINEERING" => Some(Kind::Phishing),
            "MALWARE" => Some(Kind::Malware),
            "UNWANTED_SOFTWARE" => Some(Kind::UnwantedPrograms),
            _ => None,
        })
    }
}

impl Source {
    /// The question has nothing in it that tells about the person, but it comes from their address in
    /// the network.
    async fn ask<T: DeserializeOwned>(&self, what: &str, about: &[(&str, String)]) -> Result<T> {
        let mut url = Url::parse(&format!("{}/v5/{what}?alt=json", self.address))?;
        url.query_pairs_mut().extend_pairs(about);
        let request = http::Request::get(url.as_str())
            .header(http::header::USER_AGENT, "RustyBrowser")
            .header("X-Goog-Api-Key", &self.key)
            .body(Empty::new().map_err(|never| match never {}).boxed())?;
        let answer = self.client.request(request).await?;
        if answer.status() != http::StatusCode::OK {
            return Err(format!("the server answered {}", answer.status()).into());
        }
        let body = Limited::new(answer.into_body(), LARGEST_ANSWER);
        Ok(serde_json::from_slice(&body.collect().await?.to_bytes())?)
    }
}

fn start(hash: &Hash) -> u32 {
    let [first, second, third, fourth, ..] = *hash;
    u32::from_be_bytes([first, second, third, fourth])
}

fn kind_of(known: &[(Hash, Kind)], hashes: &[Hash]) -> Option<Kind> {
    let found = known.iter().find(|(hash, _)| hashes.contains(hash));
    found.map(|(_, kind)| *kind)
}

/// For a text such as `300.5s`. It's zero if there is none.
fn duration(text: &str) -> Duration {
    let seconds = text.strip_suffix('s').and_then(|text| text.parse().ok());
    let duration = seconds.and_then(|it| Duration::try_from_secs_f64(it).ok());
    duration.unwrap_or_default().min(LONGEST_ANSWER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read() {
        assert_eq!(duration("300.5s"), Duration::from_millis(300_500));
        for wrong in ["", "300", "-1s", "NaNs"] {
            assert_eq!(duration(wrong), Duration::ZERO, "{wrong}");
        }
        assert_eq!(duration("1e18s"), LONGEST_ANSWER);
    }

    #[test]
    fn only_what_is_meant_for_warnings_counts() {
        let kind = |details: &str| {
            let text = format!(r#"{{ "fullHash": "", "fullHashDetails": [{details}] }}"#);
            serde_json::from_str::<FullHash>(&text).unwrap().kind()
        };
        let phishing = r#"{ "threatType": "SOCIAL_ENGINEERING" }"#;
        let in_frames = r#"{ "threatType": "MALWARE", "attributes": ["FRAME_ONLY"] }"#;
        let to_try = r#"{ "threatType": "MALWARE", "attributes": ["CANARY"] }"#;
        let both = r#"{ "threatType": "MALWARE", "attributes": ["FRAME_ONLY", "NEW"] }"#;
        let new = r#"{ "threatType": "SOMETHING_NEW" }"#;
        assert_eq!(kind(phishing), Some(Kind::Phishing));
        assert_eq!(kind(in_frames), Some(Kind::Malware));
        assert_eq!(kind(&[to_try, both, new].join(",")), None);
        assert_eq!(
            kind(&[to_try, both, new, phishing].join(",")),
            Some(Kind::Phishing)
        );
    }

    /// The lists and the answers come from Google, and its pages for such tests are in them. What this
    /// prints never has the key in it.
    #[test]
    #[ignore = "asks Google, with the key that the browser was built with"]
    fn google_warns_about_its_own_test_pages() {
        let dangers: &'static Dangers = Box::leak(Box::new(Dangers {
            source: OnceLock::new(),
            state: Mutex::new(State {
                is_ready: true,
                updates: None,
                lists: NAMES.map(|name| (name, List::default())).into(),
                answers: BTreeMap::new(),
                found: BTreeMap::new(),
                accepted: BTreeSet::new(),
            }),
        }));
        std::mem::forget(net::async_runtime::init_async_runtime());
        let source = dangers
            .source()
            .expect("the browser was built without a key");
        // The second time, Google only sends what has changed.
        for _ in 0..2 {
            let wait = source.runtime.block_on(dangers.update(source, None));
            let wait = wait.expect("there are no lists");
            println!("the next lists come in {wait:?}");
            for (name, list) in &dangers.state().lists {
                println!("{name} has {} entries", list.len());
                assert!(list.len() > 0 && !list.version.is_empty(), "{name}");
                assert!(list.len() < lists::MOST, "{name} is cut off");
            }
        }
        dangers.state().updates = Some(source.runtime.spawn(std::future::pending()));

        let tab = servo_base::id::TEST_WEBVIEW_ID;
        let check = |page: &str| {
            let answer = dangers.check(Some(tab), &Url::parse(page).unwrap());
            let is_dangerous = answer.is_some_and(|answer| source.runtime.block_on(answer));
            let kind = dangers.found(tab).map(|danger| danger.kind);
            assert_eq!(is_dangerous, kind.is_some(), "{page}");
            println!("{page}: {kind:?}");
            kind
        };
        let pages = [
            "http://testsafebrowsing.appspot.com/s/phishing.html",
            "http://testsafebrowsing.appspot.com/s/malware.html",
            "http://testsafebrowsing.appspot.com/s/unwanted.html",
            "https://www.rust-lang.org/",
        ];
        let expected = [
            Some(Kind::Phishing),
            Some(Kind::Malware),
            Some(Kind::UnwantedPrograms),
            None,
        ];
        assert_eq!(pages.map(check), expected);
    }
}
