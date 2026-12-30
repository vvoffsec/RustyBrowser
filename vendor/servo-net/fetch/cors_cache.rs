/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An implementation of the [CORS preflight cache](https://fetch.spec.whatwg.org/#cors-preflight-cache)
//! For now this library is XHR-specific.
//! For stuff involving `<img>`, `<iframe>`, `<form>`, etc please check what
//! the request mode should be and compare with the fetch spec
//! This library will eventually become the core of the Fetch crate
//! with CORSRequest being expanded into FetchRequest (etc)

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http::Method;
use http::header::HeaderName;
use net_traits::request::{CredentialsMode, NetworkPartitionKey, Origin, Request};
use quick_cache::Weighter;
use quick_cache::sync::Cache;
use servo_url::{ImmutableOrigin, ServoUrl};

/// The parts of a [cache entry](https://fetch.spec.whatwg.org/#cache-entry) that a request has to
/// match.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct CorsCacheKey {
    /// <https://fetch.spec.whatwg.org/#concept-cache-key>
    network_partition_key: NetworkPartitionKey,
    /// <https://fetch.spec.whatwg.org/#concept-cache-origin>
    origin: Option<ImmutableOrigin>,
    /// <https://fetch.spec.whatwg.org/#concept-cache-url>
    url: ServoUrl,
    /// <https://fetch.spec.whatwg.org/#concept-cache-credentials>
    credentials: bool,
}

impl CorsCacheKey {
    fn new(request: &Request, credentials: bool) -> Self {
        Self {
            network_partition_key: network_partition_key_for_request(request),
            origin: match &request.origin {
                Origin::Client => None,
                Origin::Origin(origin) => Some(origin.clone()),
            },
            url: request.current_url(),
            credentials,
        }
    }

    pub(crate) fn all_for_request(request: &Request) -> [Self; 2] {
        [true, false].map(|credentials| Self::new(request, credentials))
    }
}

/// What the last answer for a [`CorsCacheKey`] allows.
#[derive(Debug)]
struct CorsCacheEntry {
    methods: HashSet<Method>,
    headers: HashSet<HeaderName>,
    expires_at: Instant,
    size: u64,
}

#[derive(Clone)]
struct BySize;

impl Weighter<CorsCacheKey, Arc<CorsCacheEntry>> for BySize {
    fn weight(&self, _: &CorsCacheKey, entry: &Arc<CorsCacheEntry>) -> u64 {
        entry.size
    }
}

/// <https://fetch.spec.whatwg.org/#request-determine-the-network-partition-key>
pub(crate) fn network_partition_key_for_request(request: &Request) -> NetworkPartitionKey {
    // Step 1. If request’s reserved client is non-null,
    // then return the result of determining the network partition key
    // given request’s reserved client.
    // TODO

    // Step 2. If request’s client is non-null,
    // then return the result of determining the network partition key
    // given request’s client.
    // Step 3. Return null.
    request
        .client
        .as_ref()
        .and_then(|c| c.network_partition_key.clone())
}

/// The [CORS-preflight cache](https://fetch.spec.whatwg.org/#cors-preflight-cache).
///
/// Every site shares it, so its use takes the same time however much there is in it.
pub struct CorsCache(Cache<CorsCacheKey, Arc<CorsCacheEntry>, BySize>);

impl Default for CorsCache {
    fn default() -> Self {
        Self(Cache::with_weighter(1000, Self::LARGEST_SIZE, BySize))
    }
}

impl CorsCache {
    /// In bytes. A much larger answer than usual isn't kept at all.
    const LARGEST_SIZE: u64 = 16 * 1024 * 1024;

    /// The longest time that an answer is used, however long the server asks for.
    const LONGEST_MAX_AGE: Duration = Duration::from_secs(2 * 60 * 60);

    fn any_entry(&self, request: &Request, is_match: impl Fn(&CorsCacheEntry) -> bool) -> bool {
        // An answer for requests with credentials is good for those without them too.
        let keys = CorsCacheKey::all_for_request(request);
        let with_credentials = request.credentials_mode == CredentialsMode::Include;
        keys.iter()
            .take(if with_credentials { 1 } else { 2 })
            .filter_map(|key| self.0.get(key))
            .any(|entry| Instant::now() < entry.expires_at && is_match(&entry))
    }

    /// Returns true if an entry with a
    /// [matching header](https://fetch.spec.whatwg.org/#concept-cache-match-header) is found
    pub fn match_header(&self, request: &Request, header_name: &HeaderName) -> bool {
        self.any_entry(request, |entry| entry.headers.contains(header_name))
    }

    /// Returns true if an entry with a
    /// [matching method](https://fetch.spec.whatwg.org/#concept-cache-match-method) is found
    pub fn match_method(&self, request: &Request, method: &Method) -> bool {
        self.any_entry(request, |entry| entry.methods.contains(method))
    }

    /// Remembers what a server allows, in place of what it allowed before.
    pub fn store(
        &self,
        request: &Request,
        max_age: Duration,
        methods: Vec<Method>,
        headers: Vec<HeaderName>,
    ) {
        let with_credentials = request.credentials_mode == CredentialsMode::Include;
        let key = CorsCacheKey::new(request, with_credentials);
        let names = methods.iter().map(Method::as_str);
        let names = names.chain(headers.iter().map(HeaderName::as_str));
        let size = names.map(|name| name.len() + size_of::<HeaderName>()).sum::<usize>() +
            key.url.as_str().len();
        let entry = CorsCacheEntry {
            methods: methods.into_iter().collect(),
            headers: headers.into_iter().collect(),
            expires_at: Instant::now() + max_age.min(Self::LONGEST_MAX_AGE),
            size: size as u64,
        };
        self.0.insert(key, Arc::new(entry));
    }

    /// <https://fetch.spec.whatwg.org/#concept-cache-clear>
    pub(crate) fn clear(&self, keys: &[CorsCacheKey]) {
        for key in keys {
            self.0.remove(key);
        }
    }
}
