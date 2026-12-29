/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The checkpoint between a page process and the rest of the browser.
//!
//! A page process gets channels that end here, instead of the real ones for the network, for
//! storage and for the constellation. Each message is checked against the site that the process
//! was started for, so a process that a page has taken over can't reach what belongs to other
//! sites. Each process has its own thread here, so one process can't hold up another.
//!
//! Channels that come from a process, or that an answer would give to it, are replaced: an answer
//! may never carry a real channel, and the browser may never depend on a channel of a page.

use std::collections::HashSet;
use std::fmt;
use std::thread;

use crossbeam_channel::{Receiver, Select, Sender, never, unbounded};
use http::Method;
use http::header::{
    ACCEPT, ACCEPT_LANGUAGE, CACHE_CONTROL, CONTENT_LANGUAGE, CONTENT_TYPE, COOKIE, HOST,
    HeaderMap, HeaderName, HeaderValue, LOCATION, ORIGIN, PRAGMA, PROXY_AUTHORIZATION, RANGE,
    REFERER,
};
use log::{error, warn};
use net_traits::blob_url_store::{BlobTokenCommunicator, UrlWithBlobClaim};
use net_traits::filemanager_thread::FileManagerThreadMsg;
use net_traits::request::{Origin, RedirectMode, RequestBuilder, RequestId, RequestMode};
use net_traits::response::ResponseInit;
use net_traits::{
    BlobTokenRevocationRequest, CookieSource, CoreResourceMsg, CoreResourceThread, FetchChannels,
    FetchResponseMsg, NetworkError, ResourceFetchTiming, ResourceThreads, ResourceTimingType,
};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericCallback, GenericSend, GenericSender, SendError};
use servo_base::id::{PipelineId, ScriptEventLoopId, WebViewId};
use servo_constellation_traits::ScriptToConstellationMessage;
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::StorageThreads;
use storage_traits::cache_storage::CacheStorageThreadMessage;
use storage_traits::client_storage::{ClientStorageThreadMessage, StorageProxyMap};
use storage_traits::indexeddb::{IndexedDBThreadMsg, SyncOperation};
use storage_traits::webstorage_thread::WebStorageThreadMsg;

use crate::private_answers::AnswerFilter;
use crate::site::Site;

type Routed<T> = Receiver<Result<T, SendError>>;
type FromScript = (WebViewId, PipelineId, ScriptToConstellationMessage);

/// What the checkpoint passes on to the constellation.
#[derive(Debug)]
#[expect(clippy::large_enum_variant)]
pub(crate) enum GateMessage {
    /// A message from the page process with this event loop.
    Script(
        ScriptEventLoopId,
        WebViewId,
        PipelineId,
        ScriptToConstellationMessage,
    ),
    /// A page is being sent to another site, so it has to continue in another process.
    Redirect(ScriptEventLoopId, Box<CrossSiteRedirect>),
}

pub(crate) struct CrossSiteRedirect {
    pub(crate) pipeline_id: PipelineId,
    /// The answer that sends the page somewhere else.
    pub(crate) answer: ResponseInit,
    pub(crate) location: ServoUrl,
    request_id: RequestId,
    page: GenericCallback<FetchResponseMsg>,
}

impl fmt::Debug for CrossSiteRedirect {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "CrossSiteRedirect({})", self.pipeline_id)
    }
}

impl CrossSiteRedirect {
    /// Ends the load in the process that it started in.
    pub(crate) fn finish(&self, error: NetworkError) {
        fail(&self.page, self.request_id, error);
    }
}

fn fail(page: &GenericCallback<FetchResponseMsg>, id: RequestId, error: NetworkError) {
    let _ = page.send(FetchResponseMsg::ProcessResponse(id, Err(error.clone())));
    let _ = page.send(FetchResponseMsg::ProcessResponseEOF(
        id,
        Err(error),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    ));
}

/// The channels for a new page process.
pub(crate) struct GatedChannels {
    pub(crate) script: GenericSender<FromScript>,
    pub(crate) resources: ResourceThreads,
    pub(crate) storage: StorageThreads,
}

/// The browser's own ends of the channels.
pub(crate) struct RealChannels {
    pub(crate) resources: ResourceThreads,
    pub(crate) storage: StorageThreads,
    /// Made by [`crate::blob_tokens::start`].
    pub(crate) blob_tokens: CoreResourceThread,
    pub(crate) constellation: Sender<GateMessage>,
}

/// Starts the checkpoint for a process that belongs to `site`.
pub(crate) fn start(
    event_loop_id: ScriptEventLoopId,
    site: Site,
    real: RealChannels,
) -> Result<GatedChannels, SendError> {
    let (script, from_script) = routed()?;
    let (network, from_network) = routed()?;
    let (client_storage, from_client_storage) = routed()?;
    let (indexed_db, from_indexed_db) = routed()?;
    let (web_storage, from_web_storage) = routed()?;
    let (cache_storage, from_cache_storage) = routed()?;
    let (answers, to_page) = unbounded();

    let gate = Gate {
        event_loop_id,
        site,
        real,
        client_storage: client_storage.clone(),
        bottles: HashSet::new(),
        answers,
    };
    let inputs = Inputs {
        from_script,
        from_network,
        from_client_storage,
        from_indexed_db,
        from_web_storage,
        from_cache_storage,
        to_page,
    };
    thread::Builder::new()
        .name("PageGate".to_owned())
        .spawn(move || gate.run(inputs))?;

    Ok(GatedChannels {
        script,
        resources: ResourceThreads::new(network),
        storage: StorageThreads::new(client_storage, indexed_db, web_storage, cache_storage),
    })
}

fn routed<T>() -> Result<(GenericSender<T>, Routed<T>), SendError>
where
    T: for<'de> Deserialize<'de> + Serialize + Send + 'static,
{
    let (sender, receiver) = generic_channel::channel().ok_or(SendError::Disconnected)?;
    Ok((sender, receiver.route_preserving_errors()))
}

struct Inputs {
    from_script: Routed<FromScript>,
    from_network: Routed<CoreResourceMsg>,
    from_client_storage: Routed<ClientStorageThreadMessage>,
    from_indexed_db: Routed<IndexedDBThreadMsg>,
    from_web_storage: Routed<WebStorageThreadMsg>,
    from_cache_storage: Routed<CacheStorageThreadMessage>,
    to_page: Receiver<(GenericCallback<FetchResponseMsg>, FetchResponseMsg)>,
}

struct Gate {
    event_loop_id: ScriptEventLoopId,
    site: Site,
    real: RealChannels,
    /// The process's own channel for client storage, for the answers that carry it.
    client_storage: GenericSender<ClientStorageThreadMessage>,
    /// The storage areas that this process has been given.
    bottles: HashSet<i64>,
    /// For answers that are looked at before the page gets them.
    answers: Sender<(GenericCallback<FetchResponseMsg>, FetchResponseMsg)>,
}

/// Why a message was refused.
type Refused = &'static str;

const OTHER_SITE: Refused = "it's about another site";
const BROWSER_ONLY: Refused = "only the browser itself may send it";

impl Gate {
    fn run(mut self, mut inputs: Inputs) {
        // The channel for client storage never closes, because this thread holds it too.
        let mut open_channels = 5;
        while open_channels > 0 {
            let mut select = Select::new();
            select.recv(&inputs.from_script);
            select.recv(&inputs.from_network);
            select.recv(&inputs.from_client_storage);
            select.recv(&inputs.from_indexed_db);
            select.recv(&inputs.from_web_storage);
            select.recv(&inputs.from_cache_storage);
            select.recv(&inputs.to_page);
            let operation = select.select();

            macro_rules! handle {
                ($input:ident, $handler:ident) => {
                    match operation.recv(&inputs.$input) {
                        Ok(Ok(message)) => self.$handler(message),
                        Ok(Err(error)) => {
                            warn!("Bad message from a page process: {error}");
                            Ok(())
                        }
                        Err(_) => {
                            inputs.$input = never();
                            open_channels -= 1;
                            Ok(())
                        }
                    }
                };
            }

            let result = match operation.index() {
                0 => handle!(from_script, script),
                1 => handle!(from_network, network),
                2 => handle!(from_client_storage, client_storage),
                3 => handle!(from_indexed_db, indexed_db),
                4 => handle!(from_web_storage, web_storage),
                5 => handle!(from_cache_storage, cache_storage),
                _ => {
                    if let Ok((page, message)) = operation.recv(&inputs.to_page) {
                        let _ = page.send(message);
                    }
                    Ok(())
                }
            };
            if let Err(reason) = result {
                error!("Refused a message from a page process: {reason}");
            }
        }
    }

    fn script(&mut self, (webview_id, pipeline_id, message): FromScript) -> Result<(), Refused> {
        // The constellation knows which pages are in which process, so it does the checks.
        let _ = self.real.constellation.send(GateMessage::Script(
            self.event_loop_id,
            webview_id,
            pipeline_id,
            message,
        ));
        Ok(())
    }

    fn check_origin(&self, origin: &ImmutableOrigin) -> Result<(), Refused> {
        self.site.may_act_as(origin).then_some(()).ok_or(OTHER_SITE)
    }

    fn check_data_of(&self, url: &ServoUrl) -> Result<(), Refused> {
        self.site
            .may_use_data_of(url)
            .then_some(())
            .ok_or(OTHER_SITE)
    }

    fn network(&mut self, message: CoreResourceMsg) -> Result<(), Refused> {
        let message = match message {
            CoreResourceMsg::Fetch(request, channels) => return self.fetch(request, channels),
            CoreResourceMsg::FetchRedirect(request, answer, page) => {
                return self.follow_redirect(request, answer, page);
            }

            // Scripts can't read cookies that are only for servers, so neither can the process.
            CoreResourceMsg::GetCookieStringForUrl(url, answer, _) => {
                if let Err(reason) = self.check_data_of(&url) {
                    let _ = answer.send(None);
                    return Err(reason);
                }
                CoreResourceMsg::GetCookieStringForUrl(url, answer, CookieSource::NonHTTP)
            }
            CoreResourceMsg::SetCookieForUrl(url, cookie, _, answer) => {
                self.check_data_of(&url)?;
                CoreResourceMsg::SetCookieForUrl(url, cookie, CookieSource::NonHTTP, answer)
            }
            CoreResourceMsg::SetCookiesForUrl(url, cookies, _) => {
                self.check_data_of(&url)?;
                CoreResourceMsg::SetCookiesForUrl(url, cookies, CookieSource::NonHTTP)
            }
            CoreResourceMsg::SetCookieForUrlAsync(id, url, cookie, _) => {
                self.check_data_of(&url)?;
                CoreResourceMsg::SetCookieForUrlAsync(id, url, cookie, CookieSource::NonHTTP)
            }
            CoreResourceMsg::GetCookieDataForUrlAsync(_, ref url, _)
            | CoreResourceMsg::GetAllCookieDataForUrlAsync(_, ref url, _)
            | CoreResourceMsg::NewCookieListener(_, _, ref url) => {
                self.check_data_of(url)?;
                message
            }

            CoreResourceMsg::NetworkMediator(_, ref origin) => {
                self.check_origin(origin)?;
                message
            }
            CoreResourceMsg::ToFileManager(message) => match self.file(message)? {
                Some(message) => CoreResourceMsg::ToFileManager(message),
                None => return Ok(()),
            },

            CoreResourceMsg::RevokeTokenForFile(_) | CoreResourceMsg::RefreshTokenForFile(_) => {
                let _ = self.real.blob_tokens.send(message);
                return Ok(());
            }

            // These name something by an id that can't be guessed.
            CoreResourceMsg::Cancel(_)
            | CoreResourceMsg::RemoveCookieListener(_)
            | CoreResourceMsg::GetHistoryState(..)
            | CoreResourceMsg::SetHistoryState(..)
            | CoreResourceMsg::RemoveHistoryStates(_)
            | CoreResourceMsg::TotalSizeOfInFlightKeepAliveRecords(..) => message,

            CoreResourceMsg::GetCookiesForUrl(..)
            | CoreResourceMsg::EmbedderGetCookiesForUrl(..)
            | CoreResourceMsg::EmbedderSetCookieForUrl(..)
            | CoreResourceMsg::EmbedderClearCookies(_)
            | CoreResourceMsg::EmbedderClearSessionCookies(_)
            | CoreResourceMsg::DeleteCookiesForSites(..)
            | CoreResourceMsg::DeleteCookies(..)
            | CoreResourceMsg::DeleteSessionCookies(_)
            | CoreResourceMsg::DeleteCookie(..)
            | CoreResourceMsg::ListCookies(_)
            | CoreResourceMsg::GetCacheEntries(_)
            | CoreResourceMsg::ClearCache(_)
            | CoreResourceMsg::StoreCacheToDisk(_)
            | CoreResourceMsg::CollectMemoryReport(_)
            | CoreResourceMsg::Exit(_) => return Err(BROWSER_ONLY),
        };
        self.to_network(message);
        Ok(())
    }

    fn to_network(&self, message: CoreResourceMsg) {
        let _ = self.real.resources.core_thread.send(message);
    }

    /// Returns the message to pass on, or None if it has been answered here.
    fn file(&self, message: FileManagerThreadMsg) -> Result<Option<FileManagerThreadMsg>, Refused> {
        match message {
            FileManagerThreadMsg::SelectFiles(id, mut request, answer) => {
                self.check_origin(&request.origin)?;
                // The browser always asks the person. These two are only for Servo's own tests.
                request.accept_current_paths_for_testing = false;
                request.current_paths.clear();
                Ok(Some(FileManagerThreadMsg::SelectFiles(id, request, answer)))
            }
            FileManagerThreadMsg::GetTokenForFile(..) => {
                let _ = self
                    .real
                    .blob_tokens
                    .send(CoreResourceMsg::ToFileManager(message));
                Ok(None)
            }
            FileManagerThreadMsg::RevokeTokenForFile(token, blob_id) => {
                let request = BlobTokenRevocationRequest { token, blob_id };
                let _ = self
                    .real
                    .blob_tokens
                    .send(CoreResourceMsg::RevokeTokenForFile(request));
                Ok(None)
            }
            FileManagerThreadMsg::ReadFile(_, _, ref origin)
            | FileManagerThreadMsg::PromoteMemory(_, _, _, ref origin)
            | FileManagerThreadMsg::AddSlicedURLEntry(_, _, _, ref origin)
            | FileManagerThreadMsg::DecRef(_, ref origin, _)
            | FileManagerThreadMsg::ActivateBlobURL(_, _, ref origin)
            | FileManagerThreadMsg::RevokeBlobURL(_, ref origin, _) => {
                self.check_origin(origin)?;
                Ok(Some(message))
            }
        }
    }

    fn fetch(
        &mut self,
        mut request: RequestBuilder,
        channels: FetchChannels,
    ) -> Result<(), Refused> {
        if let Err(reason) = self.check_request(&mut request, &channels) {
            if let FetchChannels::ResponseMsg(page) = channels {
                let error = NetworkError::ResourceLoadError(reason.to_owned());
                fail(&page, request.id, error);
            }
            return Err(reason);
        }

        let channels = match channels {
            FetchChannels::ResponseMsg(page) if request.mode == RequestMode::NoCors => {
                FetchChannels::ResponseMsg(self.filtered(&request, page)?)
            }
            channels => channels,
        };
        self.to_network(CoreResourceMsg::Fetch(request, channels));
        Ok(())
    }

    /// A channel that looks at the answer of the network before `page` gets it.
    fn filtered(
        &self,
        request: &RequestBuilder,
        page: GenericCallback<FetchResponseMsg>,
    ) -> Result<GenericCallback<FetchResponseMsg>, Refused> {
        let mut filter =
            AnswerFilter::new(self.site.clone(), request.url.url(), request.destination);
        let answers = self.answers.clone();
        // This runs on a thread that all channels share, so sending to the page, which could
        // refuse to read, happens on the thread of this process.
        GenericCallback::new(move |message| {
            let Ok(message) = message else { return };
            for message in filter.next(message) {
                let _ = answers.send((page.clone(), message));
            }
        })
        .map_err(|_| "there's no channel for the answer")
    }

    /// The page's own load was answered with another address.
    fn follow_redirect(
        &mut self,
        mut request: RequestBuilder,
        mut answer: ResponseInit,
        page: GenericCallback<FetchResponseMsg>,
    ) -> Result<(), Refused> {
        let request_id = request.id;
        let refuse = |reason: Refused| {
            let error = NetworkError::ResourceLoadError(reason.to_owned());
            fail(&page, request_id, error);
            Err(reason)
        };
        if request.mode != RequestMode::Navigate {
            return refuse("only page loads follow redirects themselves");
        }
        let Some(Ok(location)) = answer.location_url.clone() else {
            return refuse("there's no address to go to");
        };
        if !matches!(location.scheme(), "http" | "https") {
            return refuse("a website can't send people to this kind of address");
        }
        if !self.site.may_show(&location) {
            let Some(pipeline_id) = request.pipeline_id else {
                return refuse("there's no page to redirect");
            };
            let redirect = CrossSiteRedirect {
                pipeline_id,
                answer,
                location,
                request_id,
                page,
            };
            let _ = self.real.constellation.send(GateMessage::Redirect(
                self.event_loop_id,
                Box::new(redirect),
            ));
            return Ok(());
        }

        // The network code reads the address from this header, not from `location_url`.
        let Ok(value) = HeaderValue::from_str(location.as_str()) else {
            return refuse("the address isn't valid");
        };
        answer.headers.insert(LOCATION, value);
        if let Err(reason) = self.check_navigation(&mut request) {
            return refuse(reason);
        }
        self.to_network(CoreResourceMsg::FetchRedirect(request, answer, page));
        Ok(())
    }

    fn check_request(
        &self,
        request: &mut RequestBuilder,
        channels: &FetchChannels,
    ) -> Result<(), Refused> {
        let is_web_socket = matches!(request.mode, RequestMode::WebSocket { .. });
        if is_web_socket != matches!(channels, FetchChannels::WebSocket { .. }) {
            return Err("its kind doesn't fit its channels");
        }
        if request.mode == RequestMode::Navigate {
            return self.check_navigation(request);
        }
        self.clean_request(request)?;

        // The network code decides with the origin what the page may read.
        let client_origin = request.client.as_ref().map(|client| &client.origin);
        for origin in [Some(&request.origin), client_origin].into_iter().flatten() {
            match origin {
                Origin::Origin(origin) => self.check_origin(origin)?,
                Origin::Client => {}
            }
        }
        if request.origin == Origin::Client && !matches!(client_origin, Some(Origin::Origin(_))) {
            return Err("it doesn't say which site it's from");
        }

        let url = request.url.url();
        match url.scheme() {
            "file" if !self.site.is_file() => return Err("websites can't read local files"),
            "blob" => self.check_data_of(&url)?,
            _ => {}
        }

        let safe_method = matches!(request.method, Method::GET | Method::HEAD | Method::POST);
        match request.mode {
            RequestMode::NoCors if !safe_method => {
                return Err("it could change something at another site without asking it");
            }
            RequestMode::NoCors => {
                request.headers = only_simple(&request.headers);
                if !has_simple_type(&request.headers) && !has_report_type(&request.headers) {
                    return Err("another site wouldn't expect this without being asked");
                }
            }
            // Makes the network code ask the other site first.
            RequestMode::CorsMode
                if !safe_method
                    || !has_simple_type(&request.headers)
                    || only_simple(&request.headers).len() != request.headers.len() =>
            {
                request.unsafe_request = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn check_navigation(&self, request: &mut RequestBuilder) -> Result<(), Refused> {
        self.clean_request(request)?;
        // The origin is that of the page with the link, so it may be another site.
        if !matches!(request.origin, Origin::Origin(_))
            && !request
                .client
                .as_ref()
                .is_some_and(|client| matches!(client.origin, Origin::Origin(_)))
        {
            return Err("it doesn't say which site it's from");
        }
        // Each redirect has to come by here.
        if request.redirect_mode != RedirectMode::Manual {
            return Err("page loads can't follow redirects by themselves");
        }
        self.site
            .may_show(&request.url)
            .then_some(())
            .ok_or("it would load a page of another site")
    }

    /// Takes out what a page process has no say in.
    fn clean_request(&self, request: &mut RequestBuilder) -> Result<(), Refused> {
        for url in std::iter::once(&request.url).chain(&request.url_list) {
            self.clean_blob(url)?;
        }
        for name in [COOKIE, HOST, ORIGIN, PROXY_AUTHORIZATION, REFERER] {
            request.headers.remove(name);
        }
        let from_browser: Vec<HeaderName> = request
            .headers
            .keys()
            .filter(|name| name.as_str().starts_with("sec-fetch-"))
            .cloned()
            .collect();
        for name in from_browser {
            request.headers.remove(name);
        }
        Ok(())
    }

    fn clean_blob(&self, url: &UrlWithBlobClaim) -> Result<(), Refused> {
        let Some(token) = url.token() else {
            return Ok(());
        };
        // Passing the token on asks for a new one through these, so they must be real.
        *token.communicator.lock() = BlobTokenCommunicator {
            revoke_sender: self.real.blob_tokens.clone(),
            refresh_token_sender: self.real.blob_tokens.clone(),
        };
        self.check_origin(&token.origin)
    }

    fn client_storage(&mut self, message: ClientStorageThreadMessage) -> Result<(), Refused> {
        let real = self.real.storage.client_storage_handle();
        match message {
            ClientStorageThreadMessage::ObtainBottleMap {
                storage_type,
                webview,
                storage_identifier,
                origin,
                sender,
            } => {
                self.check_origin(&origin)?;
                let reply = real.obtain_a_storage_bottle_map(
                    storage_type,
                    webview,
                    storage_identifier,
                    origin,
                );
                let reply = match reply.recv() {
                    Ok(Ok(area)) => {
                        self.bottles.insert(area.bottle_id);
                        Ok(StorageProxyMap {
                            bottle_id: area.bottle_id,
                            handle: self.client_storage.clone().into(),
                        })
                    }
                    Ok(Err(error)) => Err(error),
                    Err(error) => Err(error.to_string()),
                };
                let _ = sender.send(reply);
                return Ok(());
            }
            ClientStorageThreadMessage::Persisted { ref origin, .. }
            | ClientStorageThreadMessage::Persist { ref origin, .. }
            | ClientStorageThreadMessage::Estimate { ref origin, .. } => {
                self.check_origin(origin)?;
            }
            // The storage threads do this themselves. The answer is a path on this computer.
            ClientStorageThreadMessage::CreateDatabase { .. }
            | ClientStorageThreadMessage::DeleteDatabase { .. }
            | ClientStorageThreadMessage::Exit(_) => return Err(BROWSER_ONLY),
        }
        let _ = real.send(message);
        Ok(())
    }

    /// The storage threads ask through `area.handle` where to put files, so it has to be real.
    fn clean_area(&self, area: &mut StorageProxyMap) -> Result<(), Refused> {
        area.handle = self.real.storage.client_storage_handle();
        self.bottles
            .contains(&area.bottle_id)
            .then_some(())
            .ok_or("it's about a storage area that the process wasn't given")
    }

    fn indexed_db(&mut self, mut message: IndexedDBThreadMsg) -> Result<(), Refused> {
        match &mut message {
            IndexedDBThreadMsg::Sync(operation) => self.indexed_db_sync(operation)?,
            IndexedDBThreadMsg::Async(origin, ..)
            | IndexedDBThreadMsg::AsyncSchemaOperation { origin, .. } => {
                self.check_origin(origin)?
            }
            IndexedDBThreadMsg::EngineTxnBatchComplete { .. }
            | IndexedDBThreadMsg::CollectMemoryReport(_) => return Err(BROWSER_ONLY),
        }
        let _ = GenericSend::send(&self.real.storage, message);
        Ok(())
    }

    fn indexed_db_sync(&self, operation: &mut SyncOperation) -> Result<(), Refused> {
        match operation {
            SyncOperation::OpenDatabase(_, origin, _, _, _, area)
            | SyncOperation::DeleteDatabase(_, origin, _, area, _)
            | SyncOperation::AbortPendingUpgrades {
                origin,
                proxy_map: area,
                ..
            } => {
                self.check_origin(origin)?;
                self.clean_area(area)
            }
            SyncOperation::GetDatabases(_, origin)
            | SyncOperation::UpgradeVersion(_, origin, ..)
            | SyncOperation::GetObjectStore(_, origin, ..)
            | SyncOperation::Commit(_, origin, ..)
            | SyncOperation::Abort(_, origin, ..)
            | SyncOperation::UpgradeTransactionFinished { origin, .. }
            | SyncOperation::RequestHandled { origin, .. }
            | SyncOperation::CreateTransaction { origin, .. }
            | SyncOperation::TxnMaybeCommit { origin, .. }
            | SyncOperation::TransactionFinished { origin, .. }
            | SyncOperation::CloseDatabase(origin, ..)
            | SyncOperation::Version(_, origin, _)
            | SyncOperation::NotifyEndOfVersionChange { origin, .. } => self.check_origin(origin),
            SyncOperation::Exit(_) => Err(BROWSER_ONLY),
        }
    }

    fn web_storage(&mut self, message: WebStorageThreadMsg) -> Result<(), Refused> {
        match &message {
            WebStorageThreadMsg::Length(_, _, _, origin)
            | WebStorageThreadMsg::Key(_, _, _, origin, _)
            | WebStorageThreadMsg::Keys(_, _, _, origin)
            | WebStorageThreadMsg::GetItem(_, _, _, origin, _)
            | WebStorageThreadMsg::SetItem(_, _, _, origin, ..)
            | WebStorageThreadMsg::RemoveItem(_, _, _, origin, _)
            | WebStorageThreadMsg::Clear(_, _, _, origin) => self.check_origin(origin)?,
            // Copies the session of a tab to one that it opens. It shows nothing to the process.
            WebStorageThreadMsg::Clone { .. } => {}
            WebStorageThreadMsg::ListOrigins(..)
            | WebStorageThreadMsg::ClearDataForSites(..)
            | WebStorageThreadMsg::CollectMemoryReport(_)
            | WebStorageThreadMsg::Exit(_) => return Err(BROWSER_ONLY),
        }
        let _ = GenericSend::send(&self.real.storage, message);
        Ok(())
    }

    fn cache_storage(&mut self, mut message: CacheStorageThreadMessage) -> Result<(), Refused> {
        match &mut message {
            CacheStorageThreadMessage::HasCache { proxy, origin, .. }
            | CacheStorageThreadMessage::OpenCache { proxy, origin, .. }
            | CacheStorageThreadMessage::DeleteCache { proxy, origin, .. } => {
                self.check_origin(origin)?;
                self.clean_area(proxy)?;
            }
            CacheStorageThreadMessage::Keys { origin, .. } => self.check_origin(origin)?,
            CacheStorageThreadMessage::Exit(_) => return Err(BROWSER_ONLY),
        }
        let _ = GenericSend::send(&self.real.storage, message);
        Ok(())
    }
}

/// The headers that a page may send to another site without asking it first.
fn only_simple(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, _)| {
            [
                ACCEPT,
                ACCEPT_LANGUAGE,
                CACHE_CONTROL,
                CONTENT_LANGUAGE,
                CONTENT_TYPE,
                PRAGMA,
                RANGE,
            ]
            .contains(name)
                || name.as_str() == "last-event-id"
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Whether the body has a type that a form can send too.
fn has_simple_type(headers: &HeaderMap) -> bool {
    body_type(headers).is_none_or(|essence| {
        matches!(
            essence.as_str(),
            "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
        )
    })
}

/// Whether the body has one of the types that the browser reports problems with.
fn has_report_type(headers: &HeaderMap) -> bool {
    body_type(headers).is_some_and(|essence| {
        matches!(
            essence.as_str(),
            "application/csp-report" | "application/reports+json"
        )
    })
}

fn body_type(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(CONTENT_TYPE)?.to_str().unwrap_or("unreadable");
    let essence = value.split(';').next().unwrap_or_default().trim();
    Some(essence.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use embedder_traits::{EmbedderControlId, FilePickerRequest};
    use http::HeaderValue;
    use net_traits::request::Referrer;
    use servo_base::Epoch;
    use servo_base::generic_channel::GenericReceiver;
    use servo_base::id::{TEST_PIPELINE_ID, TEST_SCRIPT_EVENT_LOOP_ID, TEST_WEBVIEW_ID};
    use servo_constellation_traits::LoadData;
    use storage_traits::client_storage::StorageType;
    use storage_traits::webstorage_thread::WebStorageType;
    use uuid::Uuid;

    use super::*;

    const OWN: &str = "https://a.example/page";
    const OTHER: &str = "https://b.example/page";

    /// A checkpoint for a page of [`OWN`]. The tests are both the page and the browser.
    struct Between {
        page: GatedChannels,
        network: GenericReceiver<CoreResourceMsg>,
        client_storage: GenericReceiver<ClientStorageThreadMessage>,
        indexed_db: GenericReceiver<IndexedDBThreadMsg>,
        web_storage: GenericReceiver<WebStorageThreadMsg>,
        constellation: Receiver<GateMessage>,
    }

    fn url(address: &str) -> ServoUrl {
        ServoUrl::parse(address).unwrap()
    }

    fn origin(address: &str) -> ImmutableOrigin {
        url(address).origin()
    }

    fn between() -> Between {
        let (network_sender, network) = generic_channel::channel().unwrap();
        let (client_storage_sender, client_storage) = generic_channel::channel().unwrap();
        let (indexed_db_sender, indexed_db) = generic_channel::channel().unwrap();
        let (web_storage_sender, web_storage) = generic_channel::channel().unwrap();
        let (cache_storage_sender, _) = generic_channel::channel().unwrap();
        let (constellation_sender, constellation) = unbounded();
        let real = RealChannels {
            blob_tokens: network_sender.clone(),
            resources: ResourceThreads::new(network_sender),
            storage: StorageThreads::new(
                client_storage_sender,
                indexed_db_sender,
                web_storage_sender,
                cache_storage_sender,
            ),
            constellation: constellation_sender,
        };
        let site = Site::for_load(&LoadData::new_for_new_unrelated_webview(url(OWN)));
        Between {
            page: start(TEST_SCRIPT_EVENT_LOOP_ID, site, real).unwrap(),
            network,
            client_storage,
            indexed_db,
            web_storage,
            constellation,
        }
    }

    impl Between {
        /// What the network code gets when the page sends `message`, if anything.
        fn network(&self, message: CoreResourceMsg) -> Option<CoreResourceMsg> {
            // This one always arrives, so once it's there, `message` was let through or not.
            let end = RequestId::default();
            self.page.resources.core_thread.send(message).unwrap();
            self.page
                .resources
                .core_thread
                .send(CoreResourceMsg::Cancel(vec![end]))
                .unwrap();
            let mut passed = None;
            loop {
                match self.network.recv().unwrap() {
                    CoreResourceMsg::Cancel(ids) if ids == [end] => return passed,
                    message => passed = Some(message),
                }
            }
        }

        fn fetch(&self, request: RequestBuilder) -> Option<RequestBuilder> {
            match self.network(CoreResourceMsg::Fetch(request, page_channel().0))? {
                CoreResourceMsg::Fetch(request, _) => Some(request),
                _ => panic!("expected a request"),
            }
        }
    }

    fn page_channel() -> (FetchChannels, Receiver<FetchResponseMsg>) {
        let (sender, receiver) = unbounded();
        let page = GenericCallback::new(move |message| {
            let _ = sender.send(message.unwrap());
        });
        (FetchChannels::ResponseMsg(page.unwrap()), receiver)
    }

    fn request(address: &str, mode: RequestMode) -> RequestBuilder {
        let address = UrlWithBlobClaim::from_url_without_having_claimed_blob(url(address));
        RequestBuilder::new(None, address, Referrer::NoReferrer)
            .origin(origin(OWN))
            .mode(mode)
    }

    fn page_load(address: &str) -> RequestBuilder {
        request(address, RequestMode::Navigate)
            .redirect_mode(RedirectMode::Manual)
            .pipeline_id(Some(TEST_PIPELINE_ID))
    }

    fn redirect_to(address: &str) -> ResponseInit {
        ResponseInit {
            url: url(OWN),
            // A page process could claim something else here than in `location_url`.
            headers: HeaderMap::from_iter([(LOCATION, HeaderValue::from_static(OTHER))]),
            status_code: 302,
            referrer: None,
            location_url: Some(Ok(url(address))),
        }
    }

    #[test]
    fn cookies_of_other_sites_are_refused() {
        let between = between();
        let ask = |address: &str| {
            let (sender, answer) = generic_channel::channel().unwrap();
            let source = CookieSource::HTTP;
            let passed = between.network(CoreResourceMsg::GetCookieStringForUrl(
                url(address),
                sender,
                source,
            ));
            (passed, answer)
        };

        // Cookies that are only for servers aren't for the page's process either.
        assert!(matches!(
            ask(OWN).0,
            Some(CoreResourceMsg::GetCookieStringForUrl(
                _,
                _,
                CookieSource::NonHTTP
            ))
        ));
        let (passed, answer) = ask(OTHER);
        assert!(passed.is_none());
        assert_eq!(answer.recv().unwrap(), None);

        let set =
            |address| CoreResourceMsg::SetCookiesForUrl(url(address), vec![], CookieSource::HTTP);
        assert!(between.network(set(OWN)).is_some());
        assert!(between.network(set(OTHER)).is_none());
    }

    #[test]
    fn only_the_browser_controls_the_network() {
        let between = between();
        let (sender, _answer) = generic_channel::oneshot().unwrap();
        assert!(between.network(CoreResourceMsg::Exit(sender)).is_none());
        let (sender, _answer) = generic_channel::channel().unwrap();
        assert!(
            between
                .network(CoreResourceMsg::ListCookies(sender))
                .is_none()
        );
    }

    #[test]
    fn the_browser_always_asks_which_file_to_open() {
        let between = between();
        let pick = |address| {
            let request = FilePickerRequest {
                origin: origin(address),
                current_paths: vec!["/etc/passwd".into()],
                filter_patterns: vec![],
                allow_select_multiple: false,
                accept_current_paths_for_testing: true,
                select_directory: false,
            };
            let id = EmbedderControlId {
                webview_id: TEST_WEBVIEW_ID,
                pipeline_id: TEST_PIPELINE_ID,
                index: Epoch(0),
            };
            let answer = profile_traits::generic_callback::GenericCallback::new(|_| {}).unwrap();
            between.network(CoreResourceMsg::ToFileManager(
                FileManagerThreadMsg::SelectFiles(id, request, answer),
            ))
        };
        let Some(CoreResourceMsg::ToFileManager(FileManagerThreadMsg::SelectFiles(_, request, _))) =
            pick(OWN)
        else {
            panic!("expected the question");
        };
        assert!(request.current_paths.is_empty());
        assert!(!request.accept_current_paths_for_testing);
        assert!(pick(OTHER).is_none());
    }

    #[test]
    fn requests_say_who_they_are_from() {
        let between = between();
        let mut honest = request(OTHER, RequestMode::CorsMode);
        for name in [
            COOKIE,
            ORIGIN,
            HOST,
            HeaderName::from_static("sec-fetch-site"),
        ] {
            honest
                .headers
                .insert(name, HeaderValue::from_static("made up"));
        }
        let passed = between.fetch(honest).unwrap();
        assert!(passed.headers.is_empty());

        let lying = request(OTHER, RequestMode::CorsMode).origin(origin(OTHER));
        assert!(between.fetch(lying).is_none());
        let nameless = request(OTHER, RequestMode::CorsMode).origin(ImmutableOrigin::new_opaque());
        assert!(between.fetch(nameless).is_some());
        assert!(
            between
                .fetch(request("file:///etc/passwd", RequestMode::NoCors))
                .is_none()
        );
    }

    #[test]
    fn other_sites_are_asked_first() {
        let between = between();
        let json =
            HeaderMap::from_iter([(CONTENT_TYPE, HeaderValue::from_static("application/json"))]);
        let post = |mode| {
            request(OTHER, mode)
                .method(Method::POST)
                .headers(json.clone())
        };
        assert!(
            between
                .fetch(post(RequestMode::CorsMode))
                .unwrap()
                .unsafe_request
        );
        assert!(between.fetch(post(RequestMode::NoCors)).is_none());
        let delete = request(OTHER, RequestMode::NoCors).method(Method::DELETE);
        assert!(between.fetch(delete).is_none());
    }

    #[test]
    fn a_process_only_loads_pages_of_its_site() {
        let between = between();
        assert!(between.fetch(page_load(OWN)).is_some());
        assert!(between.fetch(page_load("https://www.a.example")).is_some());
        assert!(between.fetch(page_load(OTHER)).is_none());
        // Otherwise the network code would go to another site by itself.
        let follows = page_load(OWN).redirect_mode(RedirectMode::Follow);
        assert!(between.fetch(follows).is_none());

        let (channel, answers) = page_channel();
        let refused = CoreResourceMsg::Fetch(page_load(OTHER), channel);
        assert!(between.network(refused).is_none());
        let answer = answers.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(
            answer,
            FetchResponseMsg::ProcessResponse(_, Err(_))
        ));
    }

    #[test]
    fn redirects_to_other_sites_leave_the_process() {
        let between = between();
        let redirect = |address: &str| {
            let FetchChannels::ResponseMsg(page) = page_channel().0 else {
                unreachable!();
            };
            between.network(CoreResourceMsg::FetchRedirect(
                page_load(OWN),
                redirect_to(address),
                page,
            ))
        };

        let Some(CoreResourceMsg::FetchRedirect(_, answer, _)) =
            redirect("https://a.example/moved")
        else {
            panic!("expected the redirect");
        };
        assert_eq!(answer.headers[LOCATION], "https://a.example/moved");

        assert!(redirect(OTHER).is_none());
        let GateMessage::Redirect(event_loop, redirect_message) =
            between.constellation.recv().unwrap()
        else {
            panic!("expected the redirect");
        };
        assert_eq!(event_loop, TEST_SCRIPT_EVENT_LOOP_ID);
        assert_eq!(redirect_message.location, url(OTHER));
        assert_eq!(redirect_message.pipeline_id, TEST_PIPELINE_ID);

        assert!(redirect("file:///etc/passwd").is_none());
        assert!(between.constellation.try_recv().is_err());
    }

    #[test]
    fn local_storage_of_other_sites_is_refused() {
        let between = between();
        let ask = |address: &str| {
            let (sender, answer) = generic_channel::channel().unwrap();
            let message = WebStorageThreadMsg::Length(
                sender,
                WebStorageType::Local,
                TEST_WEBVIEW_ID,
                origin(address),
            );
            GenericSend::send(&between.page.storage, message).unwrap();
            answer
        };
        let refused = ask(OTHER);
        let _answer = ask(OWN);
        // The page isn't left waiting.
        assert!(refused.recv().is_err());
        let WebStorageThreadMsg::Length(_, _, _, asked) = between.web_storage.recv().unwrap()
        else {
            panic!("expected the question");
        };
        assert_eq!(asked, origin(OWN));
    }

    #[test]
    fn a_process_only_uses_storage_areas_that_it_was_given() {
        let between = between();
        let (own_handle, own_messages) = generic_channel::channel().unwrap();
        let delete = |bottle_id| {
            let area = StorageProxyMap {
                bottle_id,
                handle: own_handle.clone().into(),
            };
            let answer = profile_traits::generic_callback::GenericCallback::new(|_| {}).unwrap();
            let message = IndexedDBThreadMsg::Sync(SyncOperation::DeleteDatabase(
                answer,
                origin(OWN),
                "name".to_owned(),
                area,
                Uuid::new_v4(),
            ));
            GenericSend::send(&between.page.storage, message).unwrap();
        };

        let page_storage = between.page.storage.client_storage_handle();
        let answer = page_storage.obtain_a_storage_bottle_map(
            StorageType::Local,
            Some(TEST_WEBVIEW_ID),
            storage_traits::client_storage::StorageIdentifier::IndexedDB,
            origin(OWN),
        );
        let ClientStorageThreadMessage::ObtainBottleMap { sender, .. } =
            between.client_storage.recv().unwrap()
        else {
            panic!("expected the question");
        };
        let (real_handle, _) = generic_channel::channel().unwrap();
        let area = StorageProxyMap {
            bottle_id: 7,
            handle: real_handle.into(),
        };
        let _ = sender.send(Ok(area));
        assert_eq!(answer.recv().unwrap().unwrap().bottle_id, 7);

        delete(8);
        delete(7);
        let IndexedDBThreadMsg::Sync(SyncOperation::DeleteDatabase(_, _, _, area, _)) =
            between.indexed_db.recv().unwrap()
        else {
            panic!("expected the message");
        };
        assert_eq!(area.bottle_id, 7);
        // The browser asks through this where the files are, so it can't be the page's.
        let _answer = area.handle.create_database(7, "name".to_owned());
        assert!(matches!(
            between.client_storage.recv().unwrap(),
            ClientStorageThreadMessage::CreateDatabase { .. }
        ));
        assert!(own_messages.try_recv().is_err());
    }
}
