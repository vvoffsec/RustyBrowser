/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(missing_docs)]

//! A memory cache implementing the logic specified in <http://tools.ietf.org/html/rfc7234>
//! and <http://tools.ietf.org/html/rfc7232>.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc as StdArc, LazyLock};
use std::time::{Duration, SystemTime};

use headers::{CacheControl, ContentType, Expires, HeaderMapExt, LastModified, Pragma, Vary};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use hyper_serde::Serde;
use log::{debug, error, info};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::http_status::HttpStatus;
use net_traits::pub_domains::{Site, is_same_site};
use net_traits::request::{
    CacheMode, Destination, NetworkPartitionKey, Origin, Request, RequestMode,
};
use net_traits::response::{Response, ResponseBody};
use net_traits::{CacheEntryDescriptor, Metadata, ResourceFetchTiming, TlsSecurityInfo};
use parking_lot::{Mutex as ParkingLotMutex, RwLock as ParkingLotRwLock};
use quick_cache::sync::{Cache, PlaceholderGuard};
use quick_cache::{DefaultHashBuilder, Lifecycle, UnitWeighter};
use serde::{Deserialize, Serialize};
use servo_arc::Arc;
use servo_base::id::PipelineId;
use servo_config::pref;
use servo_url::{Host, ImmutableOrigin, ServoUrl};
use tokio::sync::mpsc::{UnboundedSender as TokioSender, unbounded_channel as unbounded};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock as TokioRwLock, watch};

use crate::connector::is_post_quantum;
use crate::disk_cache::DiskCache;
use crate::fetch::cors_cache::network_partition_key_for_request;
use crate::fetch::methods::{Data, DoneChannel};
use crate::http_loader::request_includes_credentials;
use crate::same_site::is_by_person;

/// A duration in seconds.
///
/// This is the same as std::time::Duration except that we do not care about nanosecond precision.
#[derive(
    Copy,
    Clone,
    Default,
    Debug,
    Deserialize,
    MallocSizeOf,
    Serialize,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
)]
struct ApproxDuration(u64);

impl ApproxDuration {
    const fn zero() -> Self {
        Self(0)
    }

    fn is_zero(&self) -> bool {
        self.0 == 0
    }

    fn saturating_sub(&self, rhs: ApproxDuration) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    fn from_secs(seconds: u64) -> Self {
        Self(seconds)
    }
}

impl From<Duration> for ApproxDuration {
    fn from(value: Duration) -> Self {
        Self(value.as_secs())
    }
}

impl std::ops::Add for ApproxDuration {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0 + rhs.0)
    }
}

impl std::ops::Sub for ApproxDuration {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0 - rhs.0)
    }
}

impl std::ops::Div<u64> for ApproxDuration {
    type Output = Self;

    fn div(self, rhs: u64) -> Self::Output {
        Self(self.0 / rhs)
    }
}

/// The key used to differentiate requests in the cache.
///
/// A server may answer a request with credentials differently, and the CORS check relies on
/// knowing which of the two an answer is for. So neither may be used in place of the other.
///
/// An answer can also depend on who asked for it, so each site has its own answers, and they are
/// apart again for each site that shows it in a frame.
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
pub struct CacheKey {
    url: ServoUrl,
    includes_credentials: bool,
    purpose: Purpose,
    partition: Option<CachePartition>,
}

/// What an answer is for. A server may give a script of its page something that must not be opened
/// as a page, and it can matter who opens a page.
#[derive(Clone, Copy, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
enum Purpose {
    PartOfPage,
    Tab(Way),
    Frame(Way),
}

/// How a page load got to its address.
#[derive(Clone, Copy, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
enum Way {
    /// Only by the website itself, or by the person.
    Own,
    /// Another website started it.
    ByOther,
    /// The same as [`Way::Own`], but another website has sent it on. It brings the same cookies.
    OverOther,
}

impl Purpose {
    /// New ones belong at the end, because their place is on the disk.
    const ALL: [Purpose; 7] = [
        Purpose::PartOfPage,
        Purpose::Tab(Way::Own),
        Purpose::Tab(Way::ByOther),
        Purpose::Frame(Way::Own),
        Purpose::Frame(Way::ByOther),
        Purpose::Tab(Way::OverOther),
        Purpose::Frame(Way::OverOther),
    ];

    fn new(request: &Request) -> Purpose {
        if request.mode != RequestMode::Navigate {
            return Purpose::PartOfPage;
        }
        let address = request.current_url().origin();
        let is_same_site = |origin: &ImmutableOrigin| is_same_site(origin, &address);
        // The page that started the load, and the servers that have sent it on.
        let is_own = is_by_person(request) ||
            matches!(&request.origin, Origin::Origin(origin) if is_same_site(origin));
        let way = if !is_own {
            Way::ByOther
        } else if request.url_list.iter().all(|url| is_same_site(&url.origin())) {
            Way::Own
        } else {
            Way::OverOther
        };
        match request.destination {
            Destination::Document => Purpose::Tab(way),
            _ => Purpose::Frame(way),
        }
    }
}

/// The part of the cache that a request may use.
/// <https://fetch.spec.whatwg.org/#http-cache-partitions>
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
pub(crate) struct CachePartition {
    top_level_site: Site,
    /// The site of the page or frame that asks, or for a page load the one that is loaded.
    site: Site,
}

impl CachePartition {
    /// <https://fetch.spec.whatwg.org/#determine-the-http-cache-partition>
    pub(crate) fn new(request: &Request) -> Option<CachePartition> {
        let top_level_site = network_partition_key_for_request(request)?;
        let site = match &request.origin {
            // The origin is that of the page that started the load.
            _ if request.mode == RequestMode::Navigate => {
                Site::from_origin(&request.current_url().origin())
            },
            Origin::Origin(origin) => Site::from_origin(origin),
            Origin::Client => return None,
        };
        Some(CachePartition {
            top_level_site,
            site,
        })
    }
}

impl CacheKey {
    /// Create a cache-key from a request.
    pub fn new(request: &Request) -> CacheKey {
        CacheKey {
            url: request.current_url(),
            includes_credentials: request_includes_credentials(request),
            purpose: Purpose::new(request),
            partition: CachePartition::new(request),
        }
    }

    /// Whether the request has a part of the cache that it may use.
    pub(crate) fn has_partition(&self) -> bool {
        self.partition.is_some()
    }

    /// The cache-keys that requests for a resolved URL can have in the same partition.
    fn all_for_url(&self, url: ServoUrl) -> impl Iterator<Item = CacheKey> {
        let partition = self.partition.clone();
        [false, true]
            .into_iter()
            .flat_map(|credentials| Purpose::ALL.map(|purpose| (credentials, purpose)))
            .map(move |(includes_credentials, purpose)| CacheKey {
                url: url.clone(),
                includes_credentials,
                purpose,
                partition: partition.clone(),
            })
    }

    /// The text that stands for this key in the disk cache. Opaque origins have none, because
    /// they never come back after a restart.
    pub(crate) fn to_disk(&self) -> Option<String> {
        let partition = self.partition.as_ref()?;
        let purpose = Purpose::ALL.iter().position(|known| *known == self.purpose)?;
        Some(format!(
            "{} {purpose} {} {} {}",
            u8::from(self.includes_credentials),
            site_to_disk(&partition.top_level_site)?,
            site_to_disk(&partition.site)?,
            self.url
        ))
    }

    /// The opposite of [`Self::to_disk`].
    pub(crate) fn from_disk(text: &str) -> Option<CacheKey> {
        let mut parts = text.splitn(5, ' ');
        let includes_credentials = parts.next()? == "1";
        let purpose = *Purpose::ALL.get(parts.next()?.parse::<usize>().ok()?)?;
        let partition = CachePartition {
            top_level_site: site_from_disk(parts.next()?)?,
            site: site_from_disk(parts.next()?)?,
        };
        Some(CacheKey {
            url: ServoUrl::parse(parts.next()?).ok()?,
            includes_credentials,
            purpose,
            partition: Some(partition),
        })
    }
}

fn site_to_disk(site: &Site) -> Option<String> {
    match site {
        Site::Opaque(_) => None,
        Site::Tuple { scheme, host } => Some(format!("{scheme}://{host}")),
    }
}

fn site_from_disk(text: &str) -> Option<Site> {
    let (scheme, host) = text.split_once("://")?;
    Some(Site::Tuple {
        scheme: scheme.to_owned(),
        host: Host::parse(host).ok()?,
    })
}

/// A complete cached resource.
#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CachedResource {
    request_headers: Serde<HeaderMap>,
    #[conditional_malloc_size_of]
    body: Arc<ParkingLotMutex<ResponseBody>>,
    #[conditional_malloc_size_of]
    aborted: Arc<AtomicBool>,
    #[conditional_malloc_size_of]
    #[serde(skip)]
    awaiting_body: Arc<ParkingLotMutex<Vec<TokioSender<Data>>>>,
    metadata: CachedMetadata,
    location_url: Option<Result<ServoUrl, String>>,
    status: HttpStatus,
    url_list: Vec<ServoUrl>,
    expires: ApproxDuration,
    stale_while_revalidate: ApproxDuration,
    #[conditional_malloc_size_of]
    #[serde(skip)]
    revalidating: StdArc<AtomicBool>,
    last_validated: SystemTime,
}

impl CachedResource {
    pub(crate) fn is_done(&self) -> bool {
        self.body.lock().is_done()
    }

    /// Whether the rest of the body is still on its way.
    fn is_arriving(&self) -> bool {
        matches!(*self.body.lock(), ResponseBody::Receiving(_))
    }

    /// About how many bytes it takes.
    fn size(&self) -> usize {
        let body = match &*self.body.lock() {
            ResponseBody::Empty => 0,
            ResponseBody::Receiving(body) | ResponseBody::Done(body) => body.len(),
        };
        let urls = self.url_list.iter().map(|url| url.as_str().len());
        body + size_of_headers(&self.request_headers) +
            size_of_headers(&self.metadata.headers.read()) +
            urls.sum::<usize>()
    }

    /// Whether this [`CachedResource`] can be used to answer the given `Request`. This
    /// is true if:
    ///
    /// 1. The resource is not for an aborted load.
    /// 2. The fields named in the `Vary` header match those of the `Request`.
    fn can_be_used_to_answer(&self, request: &Request) -> bool {
        !self.aborted.load(Ordering::Acquire) && self.vary_header_matches(&request.headers)
    }

    /// Whether the given request headers match the cached resource's request headers
    /// on every field named in the `Vary` header according to the rules specified in
    /// <https://httpwg.org/specs/rfc9111.html#caching.negotiated.responses>.
    ///
    /// > When a cache receives a request that can be satisfied by a stored response and
    /// > that stored response contains a Vary header field (Section 12.5.5 of [HTTP]), the
    /// > cache MUST NOT use that stored response without revalidation unless all the
    /// > presented request header fields nominated by that Vary field value match those
    /// > fields in the original request (i.e., the request that caused the cached response
    /// > to be stored).
    fn vary_header_matches(&self, request_headers: &HeaderMap) -> bool {
        let cached_headers = self.metadata.headers.read();
        // Every request for the address goes through the list, on threads that all sites share.
        let lists = cached_headers.get_all(header::VARY);
        if lists.iter().map(HeaderValue::len).sum::<usize>() > LONGEST_VARY ||
            lists.iter().any(|names| names.to_str().is_err())
        {
            return false;
        }
        let Some(vary_value) = cached_headers.typed_get::<Vary>() else {
            return true;
        };

        if vary_value.is_any() {
            return false;
        }

        for vary_header_field in vary_value.iter_strs() {
            if request_headers.get(vary_header_field) != self.request_headers.get(vary_header_field)
            {
                return false;
            }
        }

        true
    }
}

/// Metadata about a loaded resource, such as is obtained from HTTP headers.
#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
struct CachedMetadata {
    /// Headers
    #[conditional_malloc_size_of]
    pub headers: Arc<ParkingLotRwLock<Serde<HeaderMap>>>,
    /// Final URL after redirects.
    pub final_url: ServoUrl,
    /// MIME type / subtype.
    pub content_type: Option<Serde<ContentType>>,
    /// Character set.
    pub charset: Option<String>,
    /// HTTP Status
    pub status: HttpStatus,
    /// How the connection to the server was encrypted.
    pub tls_security_info: Option<TlsSecurityInfo>,
}

/// Whether a cached response is fresh or requires validation before or after use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationStatus {
    /// The response is fresh and can be used without any revalidation.
    Valid,
    /// The response is stale.
    Stale {
        /// Whether the stale response can be served immediately, leaving the
        /// caller responsible for revalidating it in the background.
        revalidate_in_background: bool,
    },
}

/// Wrapper around a cached response, including information on re-validation needs
pub(crate) struct CachedResponse {
    /// The response constructed from the cached resource
    pub response: Response,
    /// Whether the stored response is fresh or stale
    pub validation_status: ValidationStatus,
    /// Single-flight guard for the background revalidation.
    pub revalidation_guard: StdArc<AtomicBool>,
}

pub(crate) type CacheEntry = std::sync::Arc<TokioRwLock<Vec<CachedResource>>>;
type QuickCache =
    Cache<CacheKey, CacheEntry, UnitWeighter, DefaultHashBuilder, MemoryCacheLifecycle>;
type QuickCachePlaceholderGuard<'a> = PlaceholderGuard<
    'a,
    CacheKey,
    CacheEntry,
    UnitWeighter,
    DefaultHashBuilder,
    MemoryCacheLifecycle,
>;

/// Is this state assigned to the private or public side.
#[derive(Debug, MallocSizeOf, PartialEq)]
pub enum HttpCacheAssignment {
    /// Public Cache State, possibly stored to disk.
    Public,
    /// Private Cache State, not stored to disk.
    Private,
}

pub(crate) fn size_of_headers(headers: &HeaderMap) -> usize {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len())
        .sum()
}

/// A larger body isn't kept for the cache.
const LARGEST_BODY: usize = 50 * 1024 * 1024;

/// An answer with a longer `Vary` header is never used again.
const LONGEST_VARY: usize = 1024;

/// How many answers are kept for the same address, which can differ by the headers in `Vary`.
const MOST_FOR_ADDRESS: usize = 50;

/// How many bytes are kept of all the bodies that are on their way to the tabs of one site.
const MOST_ARRIVING_FOR_SITE: usize = 128 * 1024 * 1024;

/// The same for all sites together.
const MOST_ARRIVING: usize = 1024 * 1024 * 1024;

/// This much is always possible, so that no site stops the others.
const FEW_ARRIVING: usize = 4 * 1024 * 1024;

/// How many bytes the cache keeps, and how many of them for the tabs of one site.
const MOST_STORED: usize = 256 * 1024 * 1024;
const MOST_STORED_FOR_SITE: usize = 64 * 1024 * 1024;

/// Whose bytes are counted together.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct Owner {
    /// None for all tabs without a site together, because a page can open many of them.
    tab: NetworkPartitionKey,
    /// Set for a WebSocket or a body with a hash that a frame of another site has asked for, to the
    /// host of that site. Together, these can't use up what the page around them may have.
    frame: Option<Host>,
    /// Set for a body that nobody gets before its hash is known. Without room it fails, so what is
    /// only kept for the cache can't use that up.
    has_hash: bool,
}

impl Owner {
    fn of_body(request: &Request) -> Self {
        let tab = network_partition_key_for_request(request);
        Self {
            tab: tab.filter(|site| matches!(site, Site::Tuple { .. })),
            frame: None,
            has_hash: false,
        }
    }

    pub(crate) fn of_asker(request: &Request) -> Self {
        let body = Self::of_body(request);
        // The checkpoint leaves out the scheme of the tab's site.
        let host = |site: &Site| match site {
            Site::Tuple { host, .. } => Some(host.clone()),
            Site::Opaque(_) => None,
        };
        let frame = match &request.origin {
            Origin::Origin(origin) => host(&Site::from_origin(origin)),
            Origin::Client => None,
        };
        let frame = frame.filter(|site| Some(site) != body.tab.as_ref().and_then(host).as_ref());
        Self { frame, ..body }
    }
}

/// The bytes that are kept of bodies on their way.
type Arriving = StdArc<ParkingLotMutex<HashMap<Owner, usize>>>;

/// The same for messages that wait for the servers of WebSockets.
static MESSAGES: LazyLock<Arriving> = LazyLock::new(Default::default);

/// Counts what is kept of a body that is on its way.
pub(crate) struct ArrivingBody {
    all: Arriving,
    owner: Owner,
    size: usize,
    largest: usize,
}

impl ArrivingBody {
    /// Whether a body of this size can be kept at all.
    pub(crate) fn may_have(size: usize) -> bool {
        size <= LARGEST_BODY
    }

    /// Counts a message to the server of a WebSocket instead.
    pub(crate) fn message(owner: Owner) -> Self {
        Self {
            all: MESSAGES.clone(),
            owner,
            size: 0,
            largest: MOST_ARRIVING_FOR_SITE,
        }
    }

    /// Whether there's room for this many more bytes. If not, nothing of it may be kept.
    pub(crate) fn grow(&mut self, by: usize) -> bool {
        let mut all = self.all.lock();
        let (mut of_all, mut of_site) = (by, by);
        for (owner, size) in all.iter() {
            of_all += size;
            // All frames of other sites in a tab count together.
            let kind = |owner: &Owner| (owner.frame.is_some(), owner.has_hash);
            if owner.tab == self.owner.tab && kind(owner) == kind(&self.owner) {
                of_site += size;
            }
        }
        let have_room = of_all <= MOST_ARRIVING && of_site <= MOST_ARRIVING_FOR_SITE;
        let total = all.entry(self.owner.clone()).or_default();
        let has_room =
            (have_room || *total + by <= FEW_ARRIVING) && self.size + by <= self.largest;
        if has_room {
            self.size += by;
            *total += by;
        } else {
            *total -= std::mem::take(&mut self.size);
        }
        has_room
    }
}

impl Drop for ArrivingBody {
    fn drop(&mut self) {
        let mut all = self.all.lock();
        if let Some(total) = all.get_mut(&self.owner) {
            *total -= self.size;
            if *total == 0 {
                all.remove(&self.owner);
            }
        }
    }
}

/// A simple memory cache.
/// Elements will be evicted based on the cache heuristic. We weight elements
/// by the number of entries per given url. We evict currently a whole url.
/// The cache makes extensive use of `Arc::unwrap_or_clone or` and `Arc::into_inner`
/// to modify the cached entries. This is ok because `CachedResource` are cheap to clone
pub struct HttpCache {
    /// cached responses.
    entries: QuickCache,
    disk_cache: Option<std::sync::Arc<DiskCache>>,
    arriving: Arriving,
    /// How many bytes have arrived since the last [`Self::make_room`].
    new_bytes: AtomicUsize,
    /// The scripts and style sheets that a server was asked for, and that aren't in `entries` yet.
    asked: ParkingLotMutex<HashMap<(Option<PipelineId>, CacheKey), watch::Receiver<HeaderMap>>>,
}

/// Others who want the same file wait until this is dropped.
pub(crate) struct Asked<'a> {
    cache: &'a HttpCache,
    key: (Option<PipelineId>, CacheKey),
    /// What the request says, by which a server can tell it from others for the same address.
    sender: watch::Sender<HeaderMap>,
}

impl Asked<'_> {
    /// Tells those who wait that the server has just confirmed what is in the cache.
    pub(crate) fn is_confirmed(&self) {
        self.sender.send_modify(|_| ());
    }
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.cache.asked.lock().remove(&self.key);
    }
}

impl std::fmt::Debug for HttpCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.entries.iter()).finish()
    }
}

impl MallocSizeOf for HttpCache {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.entries
            .iter()
            .map(|(_key, entry)| entry.blocking_read().size_of(ops))
            .sum::<usize>() +
            self.disk_cache
                .as_ref()
                .map(|data| data.size_of(ops))
                .unwrap_or(0)
    }
}

impl HttpCache {
    /// Create a new HttpCache with [`HttpCacheAssignment`]
    pub fn new(assignment: HttpCacheAssignment) -> Self {
        let size = pref!(network_http_cache_size)
            .try_into()
            .expect("http_cache_size needs to fit into u64");
        let (disk_cache, lifecycle) = DiskCache::new(assignment);
        let memory_cache = Cache::with(
            size,
            size as u64,
            UnitWeighter,
            DefaultHashBuilder::default(),
            lifecycle,
        );

        Self {
            entries: memory_cache,
            disk_cache,
            arriving: Default::default(),
            new_bytes: AtomicUsize::new(0),
            asked: Default::default(),
        }
    }

    /// A page asks for its scripts and style sheets early, and once more when it comes to them.
    /// This returns what to hold until the answer is in the cache, or, as an error, what ends when
    /// the answer for the page's other fetch is there. Other pages don't wait for a server that
    /// doesn't answer this one.
    pub(crate) fn ask(
        &self,
        request: &Request,
    ) -> Option<Result<Asked<'_>, watch::Receiver<HeaderMap>>> {
        let key = (request.pipeline_id, CacheKey::new(request));
        if request.cache_mode != CacheMode::Default ||
            !matches!(request.destination, Destination::Script | Destination::Style) ||
            !key.1.has_partition()
        {
            return None;
        }
        let mut all = self.asked.lock();
        if let Some(other) = all.get(&key) {
            return Some(Err(other.clone()));
        }
        let (sender, receiver) = watch::channel(request.headers.clone());
        all.insert(key.clone(), receiver);
        Some(Ok(Asked {
            cache: self,
            key,
            sender,
        }))
    }

    /// The body of the answer to `request` starts to arrive.
    pub(crate) fn start_body(&self, request: &Request) -> ArrivingBody {
        ArrivingBody {
            all: self.arriving.clone(),
            owner: Owner::of_body(request),
            size: 0,
            largest: LARGEST_BODY,
        }
    }

    /// The same, but nobody gets the body before its hash is known.
    pub(crate) fn hold_body(&self, request: &Request) -> ArrivingBody {
        let mut body = self.start_body(request);
        body.owner = Owner {
            has_hash: true,
            ..Owner::of_asker(request)
        };
        body
    }

    /// An answer of this size has arrived. Looking through the cache takes a moment, so that only
    /// happens after every 16 MB.
    pub(crate) fn body_arrived(&self, size: usize) {
        if self.new_bytes.fetch_add(size, Ordering::Relaxed) + size > MOST_STORED / 16 {
            self.new_bytes.store(0, Ordering::Relaxed);
            self.make_room();
        }
    }

    /// Removes the oldest answers of sites that have too many, and then the oldest of all.
    fn make_room(&self) {
        let mut stored: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                // The others are in use at this moment.
                let resources = entry.try_read().ok()?;
                let newest = resources.iter().map(|resource| resource.last_validated).max();
                let size = resources.iter().map(CachedResource::size).sum::<usize>() +
                    key.url.as_str().len();
                drop(resources);
                Some((newest, size, key, entry))
            })
            .collect();
        stored.sort_unstable_by_key(|(newest, ..)| Reverse(*newest));

        let mut total = 0;
        let mut by_site = HashMap::<_, usize>::new();
        for (_, size, key, entry) in stored {
            let site = key.partition.as_ref().map(|partition| partition.top_level_site.clone());
            let of_site = by_site.entry(site).or_default();
            if *of_site + size <= MOST_STORED_FOR_SITE && total + size <= MOST_STORED {
                *of_site += size;
                total += size;
                continue;
            }
            if let Ok(mut resources) = entry.try_write() {
                resources.retain(|resource| {
                    let is_arriving = resource.is_arriving();
                    if !is_arriving {
                        for waiting in resource.awaiting_body.lock().drain(..) {
                            let _ = waiting.send(Data::Done);
                        }
                    }
                    is_arriving
                });
            }
            drop(entry);
            // Others could still put something into an entry that they hold.
            self.entries.remove_if(&key, |entry| {
                StdArc::strong_count(entry) == 1 &&
                    entry.try_read().is_ok_and(|resources| resources.is_empty())
            });
        }
    }

    #[expect(clippy::len_without_is_empty)]
    /// The number of entries in the memory cache. This does not say anything about the disk cache.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Saves removes all elements from the memory cache and stores them in the disk cache.
    pub async fn drain_to_disk(&self) {
        if let Some(disk_cache) = &self.disk_cache {
            log::info!("Storing http cache to disk");
            let entries: Vec<_> = self.entries.drain().collect();
            for (key, entry) in entries {
                disk_cache.store(key, entry).await;
            }
        }
    }
}

#[derive(Clone)]
/// The lifecycle hooks of the HttpCache.
/// Responsible for moving data to the disk.
pub struct MemoryCacheLifecycle {
    pub(crate) disk_cache: Option<StdArc<DiskCache>>,
}

impl MemoryCacheLifecycle {
    pub(crate) fn empty() -> MemoryCacheLifecycle {
        MemoryCacheLifecycle { disk_cache: None }
    }
}

impl Lifecycle<CacheKey, CacheEntry> for MemoryCacheLifecycle {
    type RequestState = ();

    // Cached Resources that are not complete could get evicted which means they cannot fill their body.
    // We allow unfinished resources to stay in the cache.
    fn is_pinned(&self, key: &CacheKey, val: &CacheEntry) -> bool {
        let pinned = val
            .try_read()
            .map(|cached_resources| cached_resources.iter().any(CachedResource::is_arriving))
            .unwrap_or(true);
        info!("Key {key:?} is pinned",);
        pinned
    }

    fn on_evict(&self, _state: &mut Self::RequestState, key: CacheKey, value: CacheEntry) {
        info!("Evicting {key:?} from memory cache");
        if let Some(disk_cache_data) = &self.disk_cache {
            let disk_cache_data = disk_cache_data.clone();
            tokio::spawn(async move { disk_cache_data.store(key, value).await });
        }
    }
}

/// Determine if a response is cacheable by default <https://tools.ietf.org/html/rfc7231#section-6.1>
fn is_cacheable_by_default(status_code: StatusCode) -> bool {
    matches!(
        status_code.as_u16(),
        200 | 203 | 204 | 300 | 301 | 404 | 405 | 410 | 414 | 501
    )
}

/// Determine if a given response is cacheable.
/// Based on <https://tools.ietf.org/html/rfc7234#section-3>
fn response_is_cacheable(metadata: &Metadata) -> bool {
    // The first kind of response does not have a body. It just freshens existing cached resources.
    // The others are only for the range that was asked for.
    if matches!(
        metadata.status.try_code(),
        Some(
            StatusCode::NOT_MODIFIED |
                StatusCode::PARTIAL_CONTENT |
                StatusCode::RANGE_NOT_SATISFIABLE
        )
    ) {
        return false;
    }

    // Resources with `Vary: '*'` can never be returned as cache results, so
    // do not store them in the cache.
    let headers = metadata.headers.as_ref().unwrap();
    if headers
        .typed_get::<Vary>()
        .is_some_and(|vary| vary.is_any())
    {
        return false;
    }

    // TODO: if we determine that this cache should be considered shared:
    // 1. check for absence of private response directive <https://tools.ietf.org/html/rfc7234#section-5.2.2.6>
    // 2. check for absence of the Authorization header field.
    let mut is_cacheable = false;
    if headers.contains_key(header::EXPIRES) ||
        headers.contains_key(header::LAST_MODIFIED) ||
        headers.contains_key(header::ETAG)
    {
        is_cacheable = true;
    }
    if let Some(ref directive) = headers.typed_get::<CacheControl>() {
        if directive.no_store() {
            return false;
        }
        if directive.public() ||
            directive.s_max_age().is_some() ||
            directive.max_age().is_some() ||
            directive.no_cache()
        {
            // If cache-control is understood, we can use it and ignore pragma.
            return true;
        }
    }
    if let Some(pragma) = headers.typed_get::<Pragma>() &&
        pragma.is_no_cache()
    {
        return false;
    }

    is_cacheable
}

/// Calculating Age
/// <https://tools.ietf.org/html/rfc7234#section-4.2.3>
fn calculate_response_age(response: &Response) -> ApproxDuration {
    // TODO: follow the spec more closely (Date headers, request/response lag, ...)
    response
        .headers
        .get(header::AGE)
        .and_then(|age_header| age_header.to_str().ok())
        .and_then(|age_string| age_string.parse::<u64>().ok())
        .map(ApproxDuration::from_secs)
        .unwrap_or_default()
}

/// Determine the expiry date from relevant headers,
/// or uses a heuristic if none are present.
fn get_response_expiry(response: &Response) -> ApproxDuration {
    // Calculating Freshness Lifetime <https://tools.ietf.org/html/rfc7234#section-4.2.1>
    let age = calculate_response_age(response);
    let now = SystemTime::now();
    if let Some(directives) = response.headers.typed_get::<CacheControl>() {
        if directives.no_cache() {
            // Requires validation on first use.
            return ApproxDuration::zero();
        }
        if let Some(max_age) = directives.max_age().or(directives.s_max_age()) {
            let max_age: ApproxDuration = max_age.into();
            return max_age.saturating_sub(age);
        }
    }
    match response.headers.typed_get::<Expires>() {
        Some(expiry) => {
            // `duration_since` fails if `now` is later than `expiry_time` in which case,
            // this whole thing return `Duration::ZERO`.
            let expiry_time: SystemTime = expiry.into();
            return expiry_time
                .duration_since(now)
                .map(|duration| duration.into())
                .unwrap_or(ApproxDuration::zero());
        },
        // Malformed Expires header, shouldn't be used to construct a valid response.
        None if response.headers.contains_key(header::EXPIRES) => return ApproxDuration::zero(),
        _ => {},
    }
    // Calculating Heuristic Freshness
    // <https://tools.ietf.org/html/rfc7234#section-4.2.2>
    if let Some(ref code) = response.status.try_code() {
        // <https://tools.ietf.org/html/rfc7234#section-5.5.4>
        // Since presently we do not generate a Warning header field with a 113 warn-code,
        // 24 hours minus response age is the max for heuristic calculation.
        let max_heuristic = ApproxDuration::from_secs(24 * 60 * 60).saturating_sub(age);
        let heuristic_freshness = if let Some(last_modified) =
            // If the response has a Last-Modified header field,
            // caches are encouraged to use a heuristic expiration value
            // that is no more than some fraction of the interval since that time.
            response.headers.typed_get::<LastModified>()
        {
            // `time_since_last_modified` will be `Duration::ZERO` if `last_modified` is
            // after `now`.
            let last_modified: SystemTime = last_modified.into();
            let time_since_last_modified: ApproxDuration =
                now.duration_since(last_modified).unwrap_or_default().into();

            // A typical setting of this fraction might be 10%.
            let raw_heuristic_calc = time_since_last_modified / 10;
            if raw_heuristic_calc < max_heuristic {
                raw_heuristic_calc
            } else {
                max_heuristic
            }
        } else {
            // Compatible with other browsers.
            ApproxDuration::zero()
        };
        if is_cacheable_by_default(*code) {
            // Status codes that are cacheable by default can use heuristics to determine freshness.
            return heuristic_freshness;
        }
        // Other status codes can only use heuristic freshness if the public cache directive is present.
        if let Some(ref directives) = response.headers.typed_get::<CacheControl>() &&
            directives.public()
        {
            return heuristic_freshness;
        }
    }
    // Requires validation upon first use as default.
    ApproxDuration::zero()
}

/// The `headers` crate's `CacheControl` does not understand `stale-while-revalidate` directive,
/// so we need to parse the raw `Cache-Control` header values.
/// <https://datatracker.ietf.org/doc/html/rfc5861#section-3>
fn get_stale_while_revalidate(headers: &HeaderMap) -> ApproxDuration {
    for value in headers.get_all(header::CACHE_CONTROL) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for directive in value.split(',') {
            let directive = directive.trim();
            let Some((name, argument)) = directive.split_once('=') else {
                continue;
            };
            if !name.trim().eq_ignore_ascii_case("stale-while-revalidate") {
                continue;
            }
            // The argument is a number of seconds, optionally quoted.
            let argument = argument.trim().trim_matches('"');
            if let Ok(seconds) = argument.parse::<u64>() {
                return ApproxDuration::from_secs(seconds);
            }
        }
    }
    ApproxDuration::zero()
}

/// Determine whether the request itself demands revalidation.
/// <https://www.rfc-editor.org/rfc/rfc9111.html#section-5.2.1>
fn request_demands_revalidation(request: &Request) -> bool {
    if matches!(
        request.cache_mode,
        CacheMode::NoCache | CacheMode::Reload | CacheMode::NoStore
    ) {
        return true;
    }
    if let Some(directive) = request.headers.typed_get::<CacheControl>() {
        // The request's `no-store` directive is deliberately *not* treated as
        // demanding revalidation: https://www.rfc-editor.org/rfc/rfc9111.html#section-5.2.1.5
        // > "does not apply to the already stored response".
        if directive.no_cache() {
            return true;
        }

        if directive.max_age() == Some(Duration::ZERO) {
            return true;
        }
    }
    false
}

/// Request Cache-Control Directives
/// <https://tools.ietf.org/html/rfc7234#section-5.2.1>
fn get_expiry_adjustment_from_request_headers(
    request: &Request,
    expires: ApproxDuration,
) -> ApproxDuration {
    let Some(directive) = request.headers.typed_get::<CacheControl>() else {
        return expires;
    };

    if let Some(max_age) = directive.max_stale() {
        let max_age: ApproxDuration = max_age.into();
        return expires + max_age;
    };

    let max_age: Option<ApproxDuration> = directive.max_age().map(|max_age| max_age.into());
    match max_age {
        Some(max_age) if expires > max_age => return ApproxDuration::zero(),
        Some(max_age) => return expires - max_age,
        None => {},
    };

    if let Some(min_fresh) = directive.min_fresh() {
        let min_fresh: ApproxDuration = min_fresh.into();
        if expires < min_fresh {
            return ApproxDuration::zero();
        };
        return expires - min_fresh;
    }

    if directive.no_cache() || directive.no_store() {
        return ApproxDuration::zero();
    }

    expires
}

/// Create a CachedResponse from a request and a CachedResource.
fn create_cached_response(
    request: &Request,
    cached_resource: &CachedResource,
    cached_headers: &HeaderMap,
    done_chan: &mut DoneChannel,
) -> Option<CachedResponse> {
    debug!("creating a cached response for {:?}", request.url());
    if cached_resource.aborted.load(Ordering::Acquire) {
        return None;
    }
    let resource_timing = ResourceFetchTiming::new(request.timing_type());
    let mut response = Response::new(cached_resource.metadata.final_url.clone(), resource_timing);
    response.headers = cached_headers.clone();
    response.body = cached_resource.body.clone();
    if let ResponseBody::Receiving(_) = *cached_resource.body.lock() {
        debug!("existing body is in progress");
        let (done_sender, done_receiver) = unbounded();
        *done_chan = Some((done_sender.clone(), done_receiver));
        cached_resource.awaiting_body.lock().push(done_sender);
    }
    response
        .location_url
        .clone_from(&cached_resource.location_url);
    response.status.clone_from(&cached_resource.status);
    response.url_list.clone_from(&cached_resource.url_list);
    response.referrer = request.referrer.to_url().cloned();
    response.referrer_policy = request.referrer_policy;
    response.aborted = cached_resource.aborted.clone();
    response
        .tls_security_info
        .clone_from(&cached_resource.metadata.tls_security_info);

    let expires = cached_resource.expires;
    let adjusted_expires = get_expiry_adjustment_from_request_headers(request, expires);
    let Ok(time_since_validated) = SystemTime::now().duration_since(cached_resource.last_validated)
    else {
        return None;
    };

    let time_since_validated: ApproxDuration = time_since_validated.into();
    // TODO: take must-revalidate into account <https://tools.ietf.org/html/rfc7234#section-5.2.2.1>
    // TODO: if this cache is to be considered shared, take proxy-revalidate into account
    // <https://tools.ietf.org/html/rfc7234#section-5.2.2.7>
    let has_expired = adjusted_expires <= time_since_validated;

    // - fresh: return immediately, no validation.
    // - stale:
    //    - within the stale-while-revalidate window: return immediately + revalidate in the background
    //    - beyond the stale-while-revalidate window: synchronous validation is required.
    let stale_for = time_since_validated.saturating_sub(adjusted_expires);
    let within_stale_while_revalidate_window = stale_for <= cached_resource.stale_while_revalidate;
    let validation_status = if !has_expired {
        ValidationStatus::Valid
    } else {
        ValidationStatus::Stale {
            revalidate_in_background: within_stale_while_revalidate_window &&
                !cached_resource.stale_while_revalidate.is_zero() &&
                !request_demands_revalidation(request),
        }
    };

    let cached_response = CachedResponse {
        response,
        validation_status,
        revalidation_guard: cached_resource.revalidating.clone(),
    };
    Some(cached_response)
}

/// Constructing Responses from Caches.
/// <https://tools.ietf.org/html/rfc7234#section-4>
pub(crate) fn construct_response(
    request: &Request,
    done_chan: &mut DoneChannel,
    cache_result: &[CachedResource],
) -> Option<CachedResponse> {
    if pref!(network_http_cache_disabled) {
        return None;
    }

    // TODO: generate warning headers as appropriate <https://tools.ietf.org/html/rfc7234#section-5.5>
    debug!("trying to construct cache response for {:?}", request.url());
    if request.method != Method::GET {
        // Only Get requests are cached, avoid a url based match for others.
        debug!("non-GET method, not caching");
        return None;
    }
    if request.headers.contains_key(header::RANGE) {
        // The cache only has whole answers.
        return None;
    }

    let mut candidates: Vec<_> = cache_result
        .iter()
        .filter(|resource| resource.can_be_used_to_answer(request))
        .collect();

    while let Some(cached_resource) = candidates.pop() {
        // Returning a response that can be constructed
        // TODO: select the most appropriate one, using a known mechanism from a selecting header field,
        // or using the Date header to return the most recent one.
        let cached_headers = cached_resource.metadata.headers.read();
        let cached_response =
            create_cached_response(request, cached_resource, &cached_headers, done_chan);
        if let Some(cached_response) = cached_response {
            return Some(cached_response);
        }
    }
    debug!("couldn't find an appropriate response, not caching");
    // The cache wasn't able to construct anything.
    None
}

/// Whether a header describes or protects the stored body, so that it stays with it. Chrome does
/// the same.
fn belongs_to_body(name: &HeaderName) -> bool {
    let is_policy = name.as_str().starts_with("content-security-policy");
    name.as_str().starts_with("content-") && !is_policy ||
        [header::X_CONTENT_TYPE_OPTIONS, header::X_FRAME_OPTIONS].contains(name)
}

/// Freshening Stored Responses upon Validation.
/// <https://httpwg.org/specs/rfc9111.html#freshening.responses>
pub fn refresh(
    request: &Request,
    response: Response,
    done_chan: &mut DoneChannel,
    cached_resources: &mut [CachedResource],
) -> Option<Response> {
    assert_eq!(response.status, StatusCode::NOT_MODIFIED);

    // Refresh the last cached resource that can be used to answer the request.
    // TODO: This should follow the rules specified in
    // <https://httpwg.org/specs/rfc9111.html#freshening.responses> more closely.
    let cached_resource = cached_resources
        .iter_mut()
        .rfind(|resource| resource.can_be_used_to_answer(request))?;

    // done_chan will have been set to Some(..) by http_network_fetch.
    // If the body is not receiving data, set the done_chan back to None.
    // Otherwise, create a new dedicated channel to update the consumer.
    // The response constructed here will replace the 304 one from the network.
    let in_progress_channel = match &*cached_resource.body.lock() {
        ResponseBody::Receiving(..) => Some(unbounded()),
        ResponseBody::Empty | ResponseBody::Done(..) => None,
    };
    match in_progress_channel {
        Some((done_sender, done_receiver)) => {
            *done_chan = Some((done_sender.clone(), done_receiver));
            cached_resource.awaiting_body.lock().push(done_sender);
        },
        None => *done_chan = None,
    }
    // Received a response with 304 status code, in response to a request that matches a cached resource.
    // 1. update the headers of the cached resource.
    // 2. return a response, constructed from the cached resource.
    let resource_timing = ResourceFetchTiming::new(request.timing_type());
    let mut constructed_response =
        Response::new(cached_resource.metadata.final_url.clone(), resource_timing);

    constructed_response.body = cached_resource.body.clone();
    constructed_response.aborted = cached_resource.aborted.clone();

    constructed_response
        .status
        .clone_from(&cached_resource.status);
    constructed_response.referrer = request.referrer.to_url().cloned();
    constructed_response.referrer_policy = request.referrer_policy;
    constructed_response
        .status
        .clone_from(&cached_resource.status);
    constructed_response
        .url_list
        .clone_from(&cached_resource.url_list);

    // Update cached Resource with response and constructed response.
    // Bracket is to minimize lock duration.
    {
        let mut stored_headers = cached_resource.metadata.headers.write();
        let mut new_headers = response.headers;
        let names: Vec<_> = new_headers.keys().cloned().collect();
        for name in names.iter().filter(|name| belongs_to_body(name)) {
            new_headers.remove(name);
        }
        stored_headers.extend(new_headers);
        constructed_response.headers = stored_headers.clone().into_inner();
    }
    // The content came over the stored connection, and that it's still current over the new one. The
    // answer is only as well protected as the weaker of the two.
    if !response
        .tls_security_info
        .as_ref()
        .is_some_and(is_post_quantum)
    {
        cached_resource.metadata.tls_security_info = response.tls_security_info;
    }
    constructed_response
        .tls_security_info
        .clone_from(&cached_resource.metadata.tls_security_info);
    cached_resource.expires = get_response_expiry(&constructed_response);
    cached_resource.stale_while_revalidate =
        get_stale_while_revalidate(&constructed_response.headers);
    cached_resource.last_validated = SystemTime::now();

    Some(constructed_response)
}

pub(crate) fn invalidate_cached_resources(cached_resources: &mut [CachedResource]) {
    for cached_resource in cached_resources.iter_mut() {
        cached_resource.expires = ApproxDuration::zero();
    }
}

fn resolve_location_url(
    request: &Request,
    response: &Response,
    header_name: header::HeaderName,
) -> Option<ServoUrl> {
    response
        .headers
        .get(header_name)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| request.current_url().join(location).ok())
}

impl HttpCache {
    /// The body of an answer with this key has arrived, broke off or isn't kept any more. Those who
    /// wait for it get it from the cache, or have to ask the server themselves.
    pub(crate) async fn body_ended(&self, key: &CacheKey) {
        let Some(entry) = self.entries.get(key) else {
            return;
        };
        for resource in entry.read().await.iter() {
            let is_aborted = resource.aborted.load(Ordering::Acquire);
            if !is_aborted && resource.is_arriving() {
                continue;
            }
            for waiting in resource.awaiting_body.lock().drain(..) {
                let _ = waiting.send(if is_aborted { Data::Cancelled } else { Data::Done });
            }
        }
    }

    /// Returns descriptors for cache entries currently stored in this cache.
    pub(crate) fn cache_entry_descriptors(&self) -> Vec<CacheEntryDescriptor> {
        self.entries
            .iter()
            .map(|(key, _)| CacheEntryDescriptor::new(key.url.to_string()))
            .collect()
    }

    /// Clear the contents of this cache.
    pub(crate) fn clear(&self) {
        self.entries.clear();
        if let Some(disk_cache) = &self.disk_cache {
            disk_cache.clear();
        }
    }

    /// Insert a response for `request` into the cache (used by tests that need direct access).
    pub async fn store(&self, request: &Request, response: &Response) {
        let guard = self.get_or_guard(CacheKey::new(request)).await;
        guard.insert(request, response);
    }

    /// Try to construct a cached response for `request`.
    pub async fn construct_response(
        &self,
        request: &Request,
        done_chan: &mut DoneChannel,
    ) -> Option<Response> {
        let entry = self.entries.get(&CacheKey::new(request))?;
        let cached_resources = entry.read().await;
        construct_response(request, done_chan, cached_resources.as_slice())
            .map(|cached| cached.response)
    }

    /// Like [`construct_response`](Self::construct_response), but additionally
    /// reports the [`ValidationStatus`] of the constructed response.
    #[cfg(feature = "test-util")]
    pub async fn construct_response_freshness(
        &self,
        request: &Request,
        done_chan: &mut DoneChannel,
    ) -> Option<ValidationStatus> {
        let entry = self.entries.get(&CacheKey::new(request))?;
        let cached_resources = entry.read().await;
        construct_response(request, done_chan, cached_resources.as_slice())
            .map(|cached| cached.validation_status)
    }

    /// Invalidate the cache entries for the request's URL, and for those in the
    /// Location/Content-Location headers, in the request's partition.
    ///
    /// This locks one entry after the other, so the caller must not hold any itself.
    pub(crate) async fn invalidate_urls(&self, request: &Request, response: &Response) {
        let locations = [header::LOCATION, header::CONTENT_LOCATION]
            .map(|header_name| resolve_location_url(request, response, header_name));
        let urls = locations
            .into_iter()
            .flatten()
            .chain([request.current_url()]);
        let request_key = CacheKey::new(request);
        for key in urls.flat_map(|url| request_key.all_for_url(url)) {
            if let CachedResourcesOrGuard::Value(mut resources) = self.get_or_guard(key).await {
                invalidate_cached_resources(&mut resources);
            }
        }
    }

    /// If the value exist in the cache, return it. If the value does not exist, return a guard you can use to insert values in the cache.
    /// If the guard is alive, all other accesses to this function will block.
    #[servo_tracing::instrument(skip(self))]
    pub async fn get_or_guard(&self, entry_key: CacheKey) -> CachedResourcesOrGuard<'_> {
        let guard_or_value = self.entries.get_value_or_guard_async(&entry_key).await;
        if let Ok(value) = guard_or_value {
            return CachedResourcesOrGuard::Value(value.write_owned().await);
        }
        let guard = guard_or_value.unwrap_err();

        if let Some(disk_cache) = &self.disk_cache {
            if let Some(response) = disk_cache.get(entry_key).await {
                if guard.insert(response.clone()).is_err() {
                    error!(
                        "Cache guard is invalid. This should not happen. Cache will be in inconsistent state."
                    );
                }
                let response = response.write_owned().await;
                CachedResourcesOrGuard::Value(response)
            } else {
                CachedResourcesOrGuard::Guard(guard)
            }
        } else {
            CachedResourcesOrGuard::Guard(guard)
        }
    }
}

/// Returns an writeable entry into the cache or a guard for insertint an entry
/// The guard will block other queries to the cache entry in both cases.
pub enum CachedResourcesOrGuard<'a> {
    /// The value of the resource in the cache.
    Value(OwnedRwLockWriteGuard<Vec<CachedResource>>),
    /// A guard that blocks requests to the cache entry this guard is for.
    Guard(QuickCachePlaceholderGuard<'a>),
}

impl<'a> CachedResourcesOrGuard<'a> {
    /// Insert into the cache according to http spec
    pub fn insert(self, request: &Request, response: &Response) {
        // The body is already known to be too large.
        if pref!(network_http_cache_disabled) || response.aborted.load(Ordering::Acquire) {
            return;
        }

        if request.method != Method::GET {
            // Only Get requests are cached.
            return;
        }
        if request.headers.contains_key(header::AUTHORIZATION) {
            // https://tools.ietf.org/html/rfc7234#section-3.1
            // A shared cache MUST NOT use a cached response
            // to a request with an Authorization header field
            //
            // TODO: unless a cache directive that allows such
            // responses to be stored is present in the response.
            return;
        };
        let Ok(metadata): Result<Metadata, _> = response.metadata().map(Into::into) else {
            return;
        };
        if !response_is_cacheable(&metadata) {
            return;
        }
        let expiry = get_response_expiry(response);
        let stale_while_revalidate = get_stale_while_revalidate(&response.headers);
        let cacheable_metadata = CachedMetadata {
            headers: Arc::new(ParkingLotRwLock::new(Serde(response.headers.clone()))),
            final_url: metadata.final_url,
            content_type: metadata.content_type,
            charset: metadata.charset,
            status: metadata.status,
            tls_security_info: metadata.tls_security_info,
        };
        let entry_resource = CachedResource {
            request_headers: Serde(request.headers.clone()),
            body: response.body.clone(),
            aborted: response.aborted.clone(),
            awaiting_body: Arc::new(ParkingLotMutex::new(vec![])),
            metadata: cacheable_metadata,
            location_url: response.location_url.clone(),
            status: response.status.clone(),
            url_list: response.url_list.clone(),
            expires: expiry,
            stale_while_revalidate,
            revalidating: StdArc::new(AtomicBool::new(false)),
            last_validated: SystemTime::now(),
        };

        match self {
            CachedResourcesOrGuard::Value(mut cached_resources) => {
                // Ensure that any existing complete response is replaced by the new
                // complete response if the two responses match according to the fields
                // named in the `Vary` header.
                if response.status == StatusCode::OK {
                    cached_resources.retain(|cached_resource| {
                        cached_resource.status != StatusCode::OK ||
                            !cached_resource.is_done() ||
                            !cached_resource.vary_header_matches(&request.headers)
                    });
                }

                if cached_resources.len() >= MOST_FOR_ADDRESS {
                    let Some(oldest) = cached_resources.iter().position(|resource| {
                        !resource.is_arriving() && resource.awaiting_body.lock().is_empty()
                    }) else {
                        return;
                    };
                    cached_resources.remove(oldest);
                }
                cached_resources.push(entry_resource);
            },
            CachedResourcesOrGuard::Guard(placeholder_guard) => {
                if placeholder_guard
                    .insert(std::sync::Arc::new(TokioRwLock::new(vec![entry_resource])))
                    .is_err()
                {
                    error!("Could not insert into cache");
                }
            },
        }
    }

    /// If the guard is a value, return it as a mut reference. If the guard is a guard, return None
    pub fn try_as_mut(&mut self) -> Option<&mut Vec<CachedResource>> {
        match self {
            CachedResourcesOrGuard::Value(owned_rw_lock_write_guard) => {
                Some(owned_rw_lock_write_guard.as_mut())
            },
            CachedResourcesOrGuard::Guard(_) => None,
        }
    }
}
