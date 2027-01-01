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

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Receiver, Select, Sender, bounded, never, unbounded};
use embedder_traits::{
    EmbedderControlId, EmbedderControlResponse, EmbedderMsg, ScriptToEmbedderChan,
};
use http::Method;
use http::header::{
    ACCEPT, ACCEPT_LANGUAGE, CACHE_CONTROL, CONTENT_LANGUAGE, CONTENT_TYPE, COOKIE, HOST,
    HeaderMap, HeaderName, HeaderValue, LOCATION, ORIGIN, PRAGMA, PROXY_AUTHORIZATION, RANGE,
    REFERER,
};
use log::{error, warn};
use net::blocker::{self, Style};
use net::http_loader::is_name_too_long;
use net::same_site::{APART, IN_OTHER_SITE};
use net_traits::blob_url_store::{BlobTokenCommunicator, UrlWithBlobClaim};
use net_traits::fetch::headers::is_forbidden_method;
use net_traits::filemanager_thread::{FileManagerThreadMsg, GetTokenForFileReply};
use net_traits::pub_domains::Site as NetworkSite;
use net_traits::request::{
    Destination, InsecureRequestsPolicy, Origin, RedirectMode, Referrer, RequestBuilder,
    RequestClient, RequestId, RequestMode,
};
use net_traits::{
    BlobTokenRefreshRequest, BlobTokenRevocationRequest, CookieSource, CoreResourceMsg,
    CoreResourceThread, FetchChannels, FetchResponseMsg, NetworkError, ResourceFetchTiming,
    ResourceThreads, ResourceTimingType, WebSocketNetworkEvent,
};
use profile_traits::generic_callback::GenericCallback as ProfiledCallback;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{
    self, GenericCallback, GenericSend, GenericSender, ReceiveError, ReceiveResult, SendError,
};
use servo_base::id::{
    CookieStoreId, HistoryStateId, PipelineId, PipelineNamespaceRequest, ScriptEventLoopId,
    WebViewId,
};
use servo_config::pref;
use servo_constellation_traits::{LoadData, LoadOrigin, ScriptToConstellationMessage};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::StorageThreads;
use storage_traits::cache_storage::CacheStorageThreadMessage;
use storage_traits::client_storage::{
    ClientStorageThreadMessage, StorageIdentifier, StorageProxyMap,
};
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, AsyncSchemaOperation,
    IndexedDBThreadMsg, SyncOperation,
};
use storage_traits::webstorage_thread::WebStorageThreadMsg;
use uuid::Uuid;

use crate::answers::{Answers, Delivery, Running};
use crate::claims::{Claims, StateOwner};
use crate::given_loads::{GivenLoads, Redirect};
use crate::page_answers::{
    Callback, NO_CHANNEL, PassOn, ask, look_and_pass_on, pass_on_later, stand_between,
};
use crate::paint_messages::PaintRules;
use crate::site::Site;

/// How many requests and WebSockets of all processes run at once. Each one takes up to seven open
/// files, and outside of Linux the browser only has 8192.
const MOST_RUNNING: usize = 500;

/// A process of a site with fewer requests or WebSockets than this can start another even then, so
/// that a few sites don't stop the others. Those without a site can't, because one page can have
/// many of them in its frames.
const FEW_RUNNING: usize = 20;

/// But no process can start any when there are this many, because the browser would run out of
/// files.
const MOST_WITH_FEW: usize = 1000;

/// How many WebSockets a process can have, because they may never end.
const MOST_SOCKETS: usize = 100;

/// How many more of all processes wait for their turn. Each one keeps a file open as well.
const MOST_WAITING: usize = 1000;

/// A process of a site can have this many of them whatever the others do, enough for most pages.
const FEW_WAITING: usize = 100;

/// The most classes and ids that a page can ask about at once.
const MOST_NAMES: usize = 10_000;

/// How many frames or ports one message can be about.
const MOST_LISTED: usize = 10_000;

/// How many messages can wait here in each channel. Each can keep a file of the browser open. Some
/// take a while, and a process could send them faster than that.
const MOST_UNREAD: usize = 16;

/// How many can wait in the constellation. It handles those of all processes.
const MOST_AHEAD: usize = 64;

type Routed<T> = Receiver<Result<T, SendError>>;
type FromScript = (WebViewId, PipelineId, ScriptToConstellationMessage);
/// Sends an answer to the page. The constellation leaves this to the thread of the page's own
/// checkpoint, so that a page which doesn't read its answers only holds up itself.
pub(crate) type SendAnswer = Box<dyn FnOnce() + Send>;

/// How many addresses can lead to a page load. The network code gives up the next one without
/// telling the page, which then waits forever.
const MOST_HOPS: usize = 20;

/// Limits for one process, far above what pages need. Each of these stays in the browser until
/// the process ends, or longer.
const MOST_TOKENS: usize = 10_000;
const MOST_FILES: usize = 100_000;
const MOST_COOKIE_STORES: usize = 1000;
const MOST_STORAGE_USERS: usize = 1000;

/// What the checkpoint passes on to the constellation.
#[expect(clippy::large_enum_variant)]
pub(crate) enum GateMessage {
    /// A message from the page process with this event loop. The channel is for messages that have
    /// to be copied for several pages.
    Script(
        ScriptEventLoopId,
        PipelineId,
        ScriptToConstellationMessage,
        Sender<SendAnswer>,
    ),
    /// A page is being sent to another site, so it has to continue in another process.
    Redirect(ScriptEventLoopId, Box<CrossSiteRedirect>),
    /// A page was sent to another address of its site. This is what its load is now.
    Moved(ScriptEventLoopId, PipelineId, Box<LoadData>),
    /// A page process wants to make ids of its own.
    Namespace(
        ScriptEventLoopId,
        PipelineNamespaceRequest,
        Sender<SendAnswer>,
    ),
    /// The process waits until this is handled or dropped.
    Done(Sender<()>),
    /// A message for the window. The channel is for the answer if it's refused.
    Embedder(ScriptEventLoopId, EmbedderMsg, Sender<SendAnswer>),
    /// A page wants the person to pick files. This goes on once it's told whether it may, and which
    /// files the person has already dropped on it.
    PickFiles(
        ScriptEventLoopId,
        EmbedderControlId,
        Box<dyn FnOnce(Option<Vec<PathBuf>>) + Send>,
    ),
}

impl fmt::Debug for GateMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Script(id, page, message, _) => {
                write!(formatter, "Script({id:?}, {page}, {message:?})")
            }
            Self::Redirect(id, redirect) => write!(formatter, "Redirect({id:?}, {redirect:?})"),
            Self::Moved(id, page, _) => write!(formatter, "Moved({id:?}, {page})"),
            Self::Namespace(id, ..) => write!(formatter, "Namespace({id:?})"),
            Self::Done(_) => write!(formatter, "Done"),
            Self::Embedder(id, message, _) => {
                let name: &'static str = message.into();
                write!(formatter, "Embedder({id:?}, {name})")
            }
            Self::PickFiles(id, ..) => write!(formatter, "PickFiles({id:?})"),
        }
    }
}

pub(crate) struct CrossSiteRedirect {
    pub(crate) pipeline_id: PipelineId,
    /// The load as the other site gets it.
    pub(crate) load_data: LoadData,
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
    pub(crate) embedder: ScriptToEmbedderChan,
    pub(crate) namespaces: GenericSender<PipelineNamespaceRequest>,
    pub(crate) resources: ResourceThreads,
    pub(crate) storage: StorageThreads,
}

/// The browser's own ends of the channels.
pub(crate) struct RealChannels {
    pub(crate) resources: ResourceThreads,
    pub(crate) storage: StorageThreads,
    /// Made by [`crate::blob_tokens::start`].
    pub(crate) blob_tokens: CoreResourceThread,
    pub(crate) claims: Claims,
    /// Knows which pages the process has.
    pub(crate) pages: PaintRules,
    pub(crate) is_private: bool,
    /// How many requests and WebSockets of all processes are running.
    pub(crate) running: Arc<AtomicUsize>,
    /// How many requests of all processes wait.
    pub(crate) waiting: Arc<AtomicUsize>,
    pub(crate) constellation: Sender<GateMessage>,
    /// Leads back to the process, which draws its canvases itself.
    pub(crate) canvases: Option<GenericSender<ScriptToConstellationMessage>>,
}

/// Starts the checkpoint for a process that belongs to `site`.
pub(crate) fn start(
    event_loop_id: ScriptEventLoopId,
    site: Site,
    given_loads: GivenLoads,
    real: RealChannels,
) -> Result<GatedChannels, SendError> {
    let (script, from_script) = read()?;
    let (namespaces, from_namespaces) = read()?;
    let (embedder, embedder_messages) = GenericCallback::new_blocking()?;
    let embedder = for_embedder(embedder)?;
    let from_embedder = read_in_turn(move || embedder_messages.recv())?;
    let (later, from_constellation) = unbounded();
    let (copies, waiting_copies) = unbounded::<SendAnswer>();
    let (network, from_network) = read()?;
    let (client_storage, from_client_storage) = read()?;
    let (indexed_db, from_indexed_db) = read()?;
    let (web_storage, from_web_storage) = read()?;
    let (cache_storage, from_cache_storage) = read()?;
    let (tokens, from_tokens) = read()?;
    let (deliveries, to_page) = unbounded();
    let network_thread = real.resources.core_thread.clone();
    let answers = Answers::new(
        site.clone(),
        given_loads.clone(),
        network_thread,
        deliveries,
        real.running.clone(),
    )?;

    let gate = Gate {
        event_loop_id,
        state_owner: StateOwner::new(event_loop_id, &site, real.is_private),
        own_partition: NetworkSite::Opaque(ImmutableOrigin::new_opaque()),
        site,
        given_loads,
        real,
        client_storage: client_storage.clone(),
        bottles: HashSet::new(),
        storage_users: HashSet::new(),
        cookie_stores: HashSet::new(),
        token_channel: tokens,
        tokens: HashMap::new(),
        files: Default::default(),
        answers,
        waiting_fetches: VecDeque::new(),
        sockets: Arc::default(),
        later,
        copies,
        ahead: 0,
    };
    let inputs = Inputs {
        from_script,
        from_namespaces,
        from_embedder,
        from_network,
        from_client_storage,
        from_indexed_db,
        from_web_storage,
        from_cache_storage,
        to_page,
        from_constellation,
        from_tokens,
    };
    thread::Builder::new()
        .name("PageGate".to_owned())
        .spawn(move || gate.run(inputs))?;
    // Not on the thread of the checkpoint, where more and more would pile up in the meantime.
    thread::Builder::new()
        .name("PageCopies".to_owned())
        .spawn(move || waiting_copies.iter().for_each(|send| send()))?;

    Ok(GatedChannels {
        script,
        embedder,
        namespaces,
        resources: ResourceThreads::new(network),
        storage: StorageThreads::new(client_storage, indexed_db, web_storage, cache_storage),
    })
}

fn read<T>() -> Result<(GenericSender<T>, Routed<T>), SendError>
where
    T: for<'de> Deserialize<'de> + Serialize + Send + 'static,
{
    let (sender, receiver) = generic_channel::channel().ok_or(SendError::Disconnected)?;
    Ok((sender, read_in_turn(move || receiver.recv())?))
}

/// Servo only makes this type with a route, which reads without end. Both are written the same way.
fn for_embedder(callback: GenericCallback<EmbedderMsg>) -> Result<ScriptToEmbedderChan, SendError> {
    let (sender, receiver) = ipc_channel::ipc::channel()?;
    sender.send(callback)?;
    let receiver = receiver.to_opaque().to::<ScriptToEmbedderChan>();
    receiver.recv().map_err(|_| SendError::Disconnected)
}

/// Stops reading while too much waits, so that only the process itself has to wait then.
fn read_in_turn<T: Send + 'static>(
    mut receive: impl FnMut() -> ReceiveResult<T> + Send + 'static,
) -> Result<Routed<T>, SendError> {
    let (sender, messages) = bounded(MOST_UNREAD);
    thread::Builder::new()
        .name("PageMessages".to_owned())
        .spawn(move || {
            loop {
                let message = match receive() {
                    Ok(message) => Ok(message),
                    Err(ReceiveError::DeserializationFailed(error)) => {
                        Err(SendError::SerializationError(error))
                    }
                    // It couldn't be read, for example because the browser has no files left.
                    Err(ReceiveError::Io(error)) if error.kind() == ErrorKind::InvalidData => {
                        continue;
                    }
                    Err(_) => return,
                };
                if sender.send(message).is_err() {
                    return;
                }
            }
        })?;
    Ok(messages)
}

struct Inputs {
    from_script: Routed<FromScript>,
    from_namespaces: Routed<PipelineNamespaceRequest>,
    from_embedder: Routed<EmbedderMsg>,
    from_network: Routed<CoreResourceMsg>,
    from_client_storage: Routed<ClientStorageThreadMessage>,
    from_indexed_db: Routed<IndexedDBThreadMsg>,
    from_web_storage: Routed<WebStorageThreadMsg>,
    from_cache_storage: Routed<CacheStorageThreadMessage>,
    to_page: Receiver<Delivery>,
    from_constellation: Receiver<SendAnswer>,
    from_tokens: Routed<CoreResourceMsg>,
}

struct Gate {
    event_loop_id: ScriptEventLoopId,
    site: Site,
    /// The part of the web cache for requests that belong to no site. No other process uses it.
    own_partition: NetworkSite,
    given_loads: GivenLoads,
    real: RealChannels,
    /// The process's own channel for client storage, for the answers that carry it.
    client_storage: GenericSender<ClientStorageThreadMessage>,
    /// The storage areas that this process has been given.
    bottles: HashSet<i64>,
    /// The tabs and origins that this process has used storage for.
    storage_users: HashSet<(Option<WebViewId>, ImmutableOrigin)>,
    /// Who this process keeps history states for.
    state_owner: StateOwner,
    /// The process's channels for changes of cookies.
    cookie_stores: HashSet<CookieStoreId>,
    /// Where the process renews and ends its tokens for files.
    token_channel: CoreResourceThread,
    /// The files and tokens that this process holds, and how often.
    tokens: HashMap<(Uuid, Uuid), usize>,
    /// The blobs of this process, and the files that a person picked there.
    files: Files,
    /// The answers to requests, which are looked at before the page gets them.
    answers: Answers,
    waiting_fetches: VecDeque<(RequestBuilder, GenericCallback<FetchResponseMsg>, Running)>,
    /// How many WebSockets the process has.
    sockets: Arc<AtomicUsize>,
    /// For answers of the constellation, and those of the network and storage code that take
    /// longer.
    later: Sender<SendAnswer>,
    /// Leads to a thread that copies messages for several pages.
    copies: Sender<SendAnswer>,
    /// How many messages went to the constellation since it last said that it's done.
    ahead: usize,
}

/// Only the thread of the checkpoint uses this, but some of its work comes from other threads.
type Files = Arc<Mutex<HashMap<Uuid, HeldFile>>>;

/// What keeps a file in the network code.
struct HeldFile {
    origin: ImmutableOrigin,
    has_object: bool,
    has_address: bool,
}

/// The origin of the page that starts a load.
fn origin_of(load_data: &LoadData) -> Option<&ImmutableOrigin> {
    match &load_data.load_origin {
        LoadOrigin::Script(origin) => Some(origin.immutable()),
        _ => None,
    }
}

fn lock(files: &Files) -> MutexGuard<'_, HashMap<Uuid, HeldFile>> {
    files.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a message was refused.
type Refused = &'static str;

const OTHER_SITE: Refused = "it's about another site";
const BROWSER_ONLY: Refused = "only the browser itself may send it";
const NOT_USED: Refused = "this is turned off";
const OTHER_FILE: Refused = "the process doesn't have this file";
const TAKEN_ID: Refused = "it has the id of a request that is still running";

/// Some code of Servo panics if the browser has no files left. The process can go on then, without
/// what it asked for.
fn go_on(handle: impl FnOnce() -> Result<(), Refused>) -> Result<(), Refused> {
    catch_unwind(AssertUnwindSafe(handle)).unwrap_or(Err("the browser couldn't handle it"))
}

impl Gate {
    fn run(mut self, mut inputs: Inputs) {
        // The channels for client storage and for tokens never close, because this thread holds
        // them too.
        let mut open_channels = 7;
        while open_channels > 0 {
            let mut select = Select::new();
            select.recv(&inputs.from_script);
            select.recv(&inputs.from_network);
            select.recv(&inputs.from_client_storage);
            select.recv(&inputs.from_indexed_db);
            select.recv(&inputs.from_web_storage);
            select.recv(&inputs.from_cache_storage);
            select.recv(&inputs.from_namespaces);
            select.recv(&inputs.from_embedder);
            select.recv(&inputs.from_constellation);
            select.recv(&inputs.to_page);
            select.recv(&inputs.from_tokens);
            let operation = if self.waiting_fetches.is_empty() {
                select.select()
            } else if let Ok(operation) = select.select_timeout(Duration::from_secs(1)) {
                operation
            } else {
                // Requests of other processes may have ended.
                if let Err(reason) = go_on(|| self.start_waiting_fetches()) {
                    error!("Refused a message from a page process: {reason}");
                }
                continue;
            };

            macro_rules! handle {
                ($input:ident, $handler:ident) => {
                    match operation.recv(&inputs.$input) {
                        Ok(Ok(message)) => go_on(|| self.$handler(message)),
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
                6 => handle!(from_namespaces, namespace),
                7 => handle!(from_embedder, embedder),
                8 => {
                    if let Ok(send_answer) = operation.recv(&inputs.from_constellation) {
                        send_answer();
                    }
                    Ok(())
                }
                9 => {
                    if let Ok(delivery) = operation.recv(&inputs.to_page) {
                        delivery.send();
                    }
                    go_on(|| self.start_waiting_fetches())
                }
                _ => handle!(from_tokens, token),
            };
            if let Err(reason) = result {
                error!("Refused a message from a page process: {reason}");
            }
        }
        self.clean_up();
    }

    /// Ends what the process had, which it can't do itself if it was stopped.
    fn clean_up(mut self) {
        for id in std::mem::take(&mut self.cookie_stores) {
            self.to_network(CoreResourceMsg::RemoveCookieListener(id));
        }
        let running = self.answers.end();
        if !running.is_empty() {
            self.to_network(CoreResourceMsg::Cancel(running));
        }
        let states = self.real.claims.end_process(self.event_loop_id);
        if !states.is_empty() {
            self.to_network(CoreResourceMsg::RemoveHistoryStates(states));
        }
        for ((blob_id, token), count) in std::mem::take(&mut self.tokens) {
            for _ in 0..count {
                self.end_token(BlobTokenRevocationRequest { token, blob_id });
            }
        }
        let files = std::mem::take(&mut *lock(&self.files));
        // Nobody needs the answers. What still loads a file has a token for it.
        let Some((answer, _)) = generic_channel::channel() else {
            return error!("The files of a page process stay, because there's {NO_CHANNEL}");
        };
        for (id, file) in files {
            let HeldFile { origin, .. } = file;
            if file.has_address {
                let end = FileManagerThreadMsg::RevokeBlobURL(id, origin.clone(), answer.clone());
                self.to_network(CoreResourceMsg::ToFileManager(end));
            }
            if file.has_object {
                let end = FileManagerThreadMsg::DecRef(id, origin, answer.clone());
                self.to_network(CoreResourceMsg::ToFileManager(end));
            }
        }
        // This has to be last. Now nothing is left that another process could read with them.
        self.real.claims.forget_origins(self.event_loop_id);
    }

    fn script(&mut self, (tab, pipeline_id, message): FromScript) -> Result<(), Refused> {
        if matches!(
            message,
            ScriptToConstellationMessage::CreateCanvasPaintThread(..)
        ) {
            let canvases = self
                .real
                .canvases
                .as_ref()
                .ok_or("it can't have canvases")?;
            let _ = canvases.send(message);
            return Ok(());
        }
        let listed = match &message {
            ScriptToConstellationMessage::IFrameSizes(sizes) => sizes.len(),
            ScriptToConstellationMessage::CompleteMessagePortTransfer(_, ports) => ports.len(),
            ScriptToConstellationMessage::MessagePortTransferResult(_, ports, failed) => {
                ports.len() + failed.len()
            }
            _ => 0,
        };
        if listed > MOST_LISTED {
            return Err("it lists too much at once");
        }
        if let ScriptToConstellationMessage::IFrameSizes(sizes) = &message {
            let mut seen = HashSet::new();
            if !sizes.iter().all(|it| seen.insert(it.browsing_context_id)) {
                return Err("it gives a frame two sizes");
            }
        }
        // Only this process has to wait for the search.
        if let ScriptToConstellationMessage::GetHidingStyle(url, names, answer) = message {
            let style = self.hiding_style(tab, pipeline_id, &url, names.as_deref());
            let (style, result) = match style {
                Ok(style) => (style, Ok(())),
                Err(reason) => (Style::default(), Err(reason)),
            };
            let _ = answer.send((style.rules, style.needs_names));
            return result;
        }
        if matches!(message, ScriptToConstellationMessage::PipelineExited) {
            // The page code only ends what the page itself has asked for. Its own load can also
            // still wait, or arrive after this.
            self.given_loads.forget(pipeline_id);
            self.waiting_fetches.retain(|(request, ..)| {
                request.mode != RequestMode::Navigate || request.pipeline_id != Some(pipeline_id)
            });
            let load = self.answers.load_of(pipeline_id);
            if !load.is_empty() {
                self.to_network(CoreResourceMsg::Cancel(load));
            }
        }
        // Another process can hear of the origin in these.
        let origin = match &message {
            ScriptToConstellationMessage::PostMessage { source_origin, .. } => Some(source_origin),
            ScriptToConstellationMessage::RerouteMessagePort(_, task, _) => Some(&task.origin),
            ScriptToConstellationMessage::LoadUrl(load, ..) => origin_of(load),
            ScriptToConstellationMessage::ScriptLoadedURLInIFrame(load)
            | ScriptToConstellationMessage::ScriptNewIFrame(load) => origin_of(&load.load_data),
            ScriptToConstellationMessage::NewBroadcastChannelRouter(_, _, origin)
            | ScriptToConstellationMessage::RemoveBroadcastChannelRouter(_, origin)
            | ScriptToConstellationMessage::NewBroadcastChannelNameInRouter(_, _, origin)
            | ScriptToConstellationMessage::RemoveBroadcastChannelNameInRouter(_, _, origin) => {
                Some(origin)
            }
            ScriptToConstellationMessage::ScheduleBroadcast(_, message) => Some(&message.origin),
            _ => None,
        };
        // Ports and frames also pass on what comes from other processes.
        let may_be_foreign = matches!(
            message,
            ScriptToConstellationMessage::RerouteMessagePort(..)
                | ScriptToConstellationMessage::ScriptLoadedURLInIFrame(_)
        );
        if let Some(origin) = origin
            && !self.real.claims.hold_origin(self.event_loop_id, origin)
            && !may_be_foreign
        {
            return Err(OTHER_SITE);
        }
        // The constellation knows which pages are in which process, so it does the checks. It also
        // knows the tab of each page.
        self.tell_constellation(GateMessage::Script(
            self.event_loop_id,
            pipeline_id,
            message,
            self.copies.clone(),
        ));
        Ok(())
    }

    fn hiding_style(
        &self,
        tab: WebViewId,
        page: PipelineId,
        url: &ServoUrl,
        names: Option<&[String]>,
    ) -> Result<Style, Refused> {
        if !self.site.may_show(url) {
            return Err(OTHER_SITE);
        }
        if names.is_some_and(|names| names.len() > MOST_NAMES) {
            return Err("it asks about too many names at once");
        }
        let top_site = (self.real.pages).top_site(self.event_loop_id, Some(page), Some(tab));
        let top_site = top_site.as_ref().map(|(site, _)| site);
        Ok(blocker::style(top_site, url.as_url(), names))
    }

    fn namespace(&mut self, request: PipelineNamespaceRequest) -> Result<(), Refused> {
        self.tell_constellation(GateMessage::Namespace(
            self.event_loop_id,
            request,
            self.later.clone(),
        ));
        Ok(())
    }

    fn embedder(&mut self, message: EmbedderMsg) -> Result<(), Refused> {
        // The constellation knows which pages are in which tab, so it does these checks too.
        self.tell_constellation(GateMessage::Embedder(
            self.event_loop_id,
            message,
            self.later.clone(),
        ));
        Ok(())
    }

    /// Waits now and then until the constellation has handled everything from here, so that the
    /// messages of one process don't pile up there.
    fn tell_constellation(&mut self, message: GateMessage) {
        let _ = self.real.constellation.send(message);
        self.ahead += 1;
        if self.ahead == MOST_AHEAD {
            self.ahead = 0;
            let (done, is_done) = bounded(1);
            let _ = self.real.constellation.send(GateMessage::Done(done));
            let _ = is_done.recv();
        }
    }

    fn check_origin(&self, origin: &ImmutableOrigin) -> Result<(), Refused> {
        let is_own = self.site.may_act_as(origin)
            && self.real.claims.hold_origin(self.event_loop_id, origin);
        is_own.then_some(()).ok_or(OTHER_SITE)
    }

    /// Storage is only for pages with an origin of their own. Others get an error before they ask.
    fn check_storage(
        &mut self,
        tab: Option<WebViewId>,
        origin: &ImmutableOrigin,
    ) -> Result<(), Refused> {
        if !origin.is_tuple() {
            return Err("it's about storage without an origin");
        }
        self.check_origin(origin)?;
        let user = (tab, origin.clone());
        if !self.storage_users.contains(&user) {
            if self.storage_users.len() >= MOST_STORAGE_USERS {
                return Err("the process uses the storage of too many origins");
            }
            self.storage_users.insert(user);
        }
        Ok(())
    }

    /// It also tells the network code whether the page is in a tab of another website. Pages say who
    /// they are in the fragment. A lie only helps one that shares its process with the right one.
    fn check_cookies_of(&self, url: &mut ServoUrl) -> Result<(), Refused> {
        if !self.site.may_use_cookies_of(url) {
            return Err(OTHER_SITE);
        }
        let is_apart = !(self.real.pages).is_in_own_tab(self.event_loop_id, url.fragment());
        url.as_mut_url()
            .set_fragment(is_apart.then_some(IN_OTHER_SITE));
        Ok(())
    }

    fn check_cookie_store(&self, id: &CookieStoreId, url: &mut ServoUrl) -> Result<(), Refused> {
        self.check_cookies_of(url)?;
        self.cookie_stores
            .contains(id)
            .then_some(())
            .ok_or("it would answer to another process")
    }

    /// Makes the answer go through the thread of this process.
    fn pass_on<C: Callback>(&self, page: &mut C) -> Result<(), Refused> {
        pass_on_later(page, &self.later)
    }

    fn check_data_of(&self, url: &ServoUrl) -> Result<(), Refused> {
        self.site
            .may_use_data_of(url)
            .then_some(())
            .ok_or(OTHER_SITE)
    }

    fn network(&mut self, mut message: CoreResourceMsg) -> Result<(), Refused> {
        let mut answer: Option<PassOn> = None;
        match &mut message {
            CoreResourceMsg::Fetch(..)
            | CoreResourceMsg::FetchRedirect(..)
            | CoreResourceMsg::ToFileManager(_) => {
                return match message {
                    CoreResourceMsg::Fetch(request, FetchChannels::Prefetch) => {
                        self.prefetch(request)
                    }
                    CoreResourceMsg::Fetch(request, channels) => self.fetch(request, channels),
                    CoreResourceMsg::FetchRedirect(request, _, page) => {
                        self.follow_redirect(request, page)
                    }
                    CoreResourceMsg::ToFileManager(message) => self.file(message),
                    _ => Ok(()),
                };
            }

            // Scripts can't read cookies that are only for servers, so neither can the process.
            CoreResourceMsg::GetCookieStringForUrl(url, page, source) => {
                if let Err(reason) = self.check_cookies_of(url) {
                    let _ = page.send(None);
                    return Err(reason);
                }
                *source = CookieSource::NonHTTP;
                answer = Some(stand_between(page)?);
            }
            CoreResourceMsg::SetCookieForUrl(url, _, source, page) => {
                self.check_cookies_of(url)?;
                *source = CookieSource::NonHTTP;
                if let Some(page) = page {
                    answer = Some(stand_between(page)?);
                }
            }
            CoreResourceMsg::SetCookiesForUrl(url, _, source) => {
                self.check_cookies_of(url)?;
                *source = CookieSource::NonHTTP;
            }
            CoreResourceMsg::SetCookieForUrlAsync(id, url, _, source) => {
                self.check_cookie_store(id, url)?;
                *source = CookieSource::NonHTTP;
            }
            CoreResourceMsg::GetCookieDataForUrlAsync(id, url, _)
            | CoreResourceMsg::GetAllCookieDataForUrlAsync(id, url, _) => {
                self.check_cookie_store(id, url)?;
            }
            // The ids are numbers that others can guess, so a process can only use its own.
            // The other messages of the cookie store need an id from here.
            CoreResourceMsg::NewCookieListener(id, page, url) => {
                ensure_used(pref!(dom_cookiestore_enabled))?;
                self.check_cookies_of(url)?;
                if !self
                    .real
                    .claims
                    .has_namespace(self.event_loop_id, id.namespace_id)
                {
                    return Err("the id belongs to another process");
                }
                if self.cookie_stores.len() >= MOST_COOKIE_STORES {
                    return Err("the process has too many cookie stores");
                }
                self.pass_on(page)?;
                self.cookie_stores.insert(*id);
            }
            CoreResourceMsg::RemoveCookieListener(id) => {
                if !self.cookie_stores.remove(id) {
                    return Err("the id belongs to another process");
                }
            }

            CoreResourceMsg::GetHistoryState(id, page) => {
                if !self.real.claims.has_state(&self.state_owner, *id) {
                    let _ = page.send(None);
                    return Err("the history state isn't there, or belongs to another site");
                }
                answer = Some(stand_between(page)?);
            }
            CoreResourceMsg::SetHistoryState(id, state) => self.keep_history_state(*id, state)?,
            CoreResourceMsg::RemoveHistoryStates(ids) => {
                *ids = self.real.claims.remove_states(&self.state_owner, ids);
            }

            // The network code keeps every channel that it gets with these.
            CoreResourceMsg::NetworkMediator(_, origin) => {
                ensure_used(pref!(dom_serviceworker_enabled))?;
                self.check_origin(origin)?;
            }

            CoreResourceMsg::RevokeTokenForFile(_) | CoreResourceMsg::RefreshTokenForFile(_) => {
                return self.token(message);
            }

            // Requests have ids that can't be guessed.
            CoreResourceMsg::Cancel(ids) => {
                self.answers.cut_off(ids);
                self.waiting_fetches.retain(|(request, page, _)| {
                    let is_cancelled = ids.contains(&request.id);
                    if is_cancelled {
                        fail(page, request.id, NetworkError::LoadCancelled);
                    }
                    !is_cancelled
                });
            }
            // This only tells how much is being sent.
            CoreResourceMsg::TotalSizeOfInFlightKeepAliveRecords(id, page) => {
                if !self.real.pages.has_page(self.event_loop_id, *id) {
                    let _ = page.send(0);
                    return Err("it's about a page in another process");
                }
                answer = Some(stand_between(page)?);
            }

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
        }
        self.to_network(message);
        if let Some(answer) = answer {
            answer();
        }
        Ok(())
    }

    fn keep_history_state(&self, id: HistoryStateId, state: &[u8]) -> Result<(), Refused> {
        let given_up = self
            .real
            .claims
            .set_state(&self.state_owner, self.event_loop_id, id, state.len())
            .ok_or("the history state is too large, or its id belongs to another process")?;
        if !given_up.is_empty() {
            self.to_network(CoreResourceMsg::RemoveHistoryStates(given_up));
        }
        Ok(())
    }

    fn to_network(&self, message: CoreResourceMsg) {
        let _ = self.real.resources.core_thread.send(message);
    }

    fn file(&mut self, mut message: FileManagerThreadMsg) -> Result<(), Refused> {
        let mut answer: Option<PassOn> = None;
        let mut gone = None;
        match &mut message {
            FileManagerThreadMsg::SelectFiles(id, request, page) => {
                self.check_origin(&request.origin)?;
                // Only the person says which files.
                request.current_paths.clear();
                request.accept_current_paths_for_testing = false;
                let (process, id) = (self.event_loop_id, *id);
                let origin = request.origin.clone();
                let (files, claims) = (self.files.clone(), self.real.claims.clone());
                look_and_pass_on(page, &self.later, move |answer| {
                    let EmbedderControlResponse::FilePicker(Some(picked)) = answer else {
                        return;
                    };
                    let mut files = lock(&files);
                    // The page can't use any more than that.
                    let room = MOST_FILES.saturating_sub(files.len());
                    for file in picked.iter().take(room) {
                        claims.hold_file(process, file.id, &origin);
                        let held = HeldFile {
                            origin: origin.clone(),
                            has_object: true,
                            has_address: false,
                        };
                        files.insert(file.id, held);
                    }
                })?;
                let page = page.clone();
                let network = self.real.resources.core_thread.clone();
                let go_on = move |dropped: Option<Vec<PathBuf>>| {
                    if let Some(dropped) = dropped {
                        if let FileManagerThreadMsg::SelectFiles(_, request, _) = &mut message {
                            request.accept_current_paths_for_testing = !dropped.is_empty();
                            request.current_paths = dropped;
                        }
                        let _ = network.send(CoreResourceMsg::ToFileManager(message));
                    } else {
                        let _ = page.send(EmbedderControlResponse::FilePicker(None));
                    }
                };
                let ask = GateMessage::PickFiles(process, id, Box::new(go_on));
                self.tell_constellation(ask);
                return Ok(());
            }
            FileManagerThreadMsg::GetTokenForFile(file, page) => {
                let token = self.new_token(*file);
                let _ = page.send(GetTokenForFileReply {
                    token,
                    revoke_sender: self.token_channel.clone(),
                    refresh_sender: self.token_channel.clone(),
                });
                return Ok(());
            }
            FileManagerThreadMsg::RevokeTokenForFile(token, blob_id) => {
                let request = BlobTokenRevocationRequest {
                    token: *token,
                    blob_id: *blob_id,
                };
                return self.token(CoreResourceMsg::RevokeTokenForFile(request));
            }
            FileManagerThreadMsg::ReadFile(page, _, origin) => {
                self.check_origin(origin)?;
                self.pass_on(page)?;
            }
            FileManagerThreadMsg::PromoteMemory(id, blob, is_valid, origin) => {
                self.check_origin(origin)?;
                if blob.size != blob.bytes.len() as u64 {
                    return Err("the size of a blob is wrong");
                }
                // The network code counts the bytes of each process.
                blob.filename = Some(format!("{:?}", self.event_loop_id));
                let mut files = lock(&self.files);
                if files.len() >= MOST_FILES || files.contains_key(id) {
                    return Err("it has too many blobs, or the id is taken");
                }
                if !self.real.claims.hold_file(self.event_loop_id, *id, origin) {
                    return Err(OTHER_FILE);
                }
                let held = HeldFile {
                    origin: origin.clone(),
                    has_object: true,
                    has_address: *is_valid,
                };
                files.insert(*id, held);
            }
            // Our page code makes a whole blob out of a part.
            FileManagerThreadMsg::AddSlicedURLEntry(..) => return Err(NOT_USED),
            FileManagerThreadMsg::DecRef(id, origin, page) => {
                self.check_origin(origin)?;
                answer = Some(stand_between(page)?);
                let mut files = lock(&self.files);
                let file = files.get_mut(id);
                let file = file.filter(|file| file.has_object && file.origin == *origin);
                let file = file.ok_or(OTHER_FILE)?;
                file.has_object = false;
                if !file.has_address {
                    files.remove(id);
                    gone = Some(*id);
                }
            }
            FileManagerThreadMsg::ActivateBlobURL(id, page, origin) => {
                self.check_origin(origin)?;
                let mut files = lock(&self.files);
                let file = files.get_mut(id).filter(|file| file.has_object);
                file.ok_or(OTHER_FILE)?.has_address = true;
                answer = Some(stand_between(page)?);
            }
            // Pages can also end the addresses of other pages with the same origin.
            FileManagerThreadMsg::RevokeBlobURL(id, origin, page) => {
                self.check_origin(origin)?;
                answer = Some(stand_between(page)?);
                let mut files = lock(&self.files);
                // The network code keeps a blob of any other origin.
                if let Some(file) = files.get_mut(id).filter(|file| file.origin == *origin) {
                    file.has_address = false;
                    if !file.has_object {
                        files.remove(id);
                        gone = Some(*id);
                    }
                }
            }
        }
        self.to_network(CoreResourceMsg::ToFileManager(message));
        if let Some(id) = gone {
            // From here on the network code gives out no token for it any more.
            self.real.claims.forget_file(id);
        }
        if let Some(answer) = answer {
            answer();
        }
        Ok(())
    }

    /// Handles what the process says about tokens for files that it already has.
    fn token(&mut self, message: CoreResourceMsg) -> Result<(), Refused> {
        match message {
            CoreResourceMsg::RefreshTokenForFile(request) => {
                let file = request.blob_id;
                let has_one = self.tokens.keys().any(|(id, _)| *id == file);
                if !has_one || self.tokens.len() >= MOST_TOKENS {
                    // The process needs an answer. This one won't give access to anything.
                    let _ = request.new_token_sender.send(Uuid::new_v4());
                    return Err("the process has too many tokens, or none for this file");
                }
                let token = ask(|new_token_sender| {
                    let question = CoreResourceMsg::RefreshTokenForFile(BlobTokenRefreshRequest {
                        blob_id: file,
                        new_token_sender,
                    });
                    let _ = self.real.blob_tokens.send(question);
                });
                let Some(token) = token else { return Ok(()) };
                self.hold_token(file, token);
                let _ = request.new_token_sender.send(token);
                Ok(())
            }
            CoreResourceMsg::RevokeTokenForFile(request) => {
                self.let_go_of_token(request.blob_id, request.token)?;
                self.end_token(request);
                Ok(())
            }
            _ => Err("this channel is only for tokens"),
        }
    }

    fn new_token(&mut self, file: Uuid) -> Option<Uuid> {
        let is_foreign = self.real.claims.is_foreign_file(self.event_loop_id, file);
        if is_foreign || self.tokens.len() >= MOST_TOKENS {
            return None;
        }
        let reply: GetTokenForFileReply = ask(|sender| {
            let question = FileManagerThreadMsg::GetTokenForFile(file, sender);
            let _ = self
                .real
                .blob_tokens
                .send(CoreResourceMsg::ToFileManager(question));
        })?;
        self.hold_token(file, reply.token?);
        reply.token
    }

    fn hold_token(&mut self, file: Uuid, token: Uuid) {
        *self.tokens.entry((file, token)).or_default() += 1;
    }

    fn let_go_of_token(&mut self, file: Uuid, token: Uuid) -> Result<(), Refused> {
        let Some(count) = self.tokens.get_mut(&(file, token)) else {
            return Err("it's about a token that the process doesn't have");
        };
        *count -= 1;
        if *count == 0 {
            self.tokens.remove(&(file, token));
        }
        Ok(())
    }

    fn end_token(&self, request: BlobTokenRevocationRequest) {
        let _ = self
            .real
            .blob_tokens
            .send(CoreResourceMsg::RevokeTokenForFile(request));
    }

    fn fetch(
        &mut self,
        mut request: RequestBuilder,
        mut channels: FetchChannels,
    ) -> Result<(), Refused> {
        // The network code would load the last of these instead of the address that is checked
        // below. For a first request it's the same one.
        let led_here = std::mem::take(&mut request.url_list);
        let mut checked = self.check_request(&mut request, &channels);
        // The rest of a video or sound comes from where a redirect led before. The page says so,
        // because its rules leave out the path then. The network code only trusts such requests
        // less.
        if matches!(request.destination, Destination::Audio | Destination::Video)
            && let [first, _] = &led_here[..]
            && matches!(first.scheme(), "http" | "https")
            && self.check_address(first).is_ok()
        {
            // Without its token, which would ask the page for a new one.
            let first = UrlWithBlobClaim::from_url_without_having_claimed_blob(first.url());
            request.url_list = vec![first, request.url.clone()];
        }
        if checked.is_ok()
            && let FetchChannels::WebSocket { event_sender, .. } = &mut channels
        {
            checked = self.count_socket(event_sender);
        }
        if let Err(reason) = checked {
            match channels {
                FetchChannels::ResponseMsg(page) => {
                    let error = NetworkError::ResourceLoadError(reason.to_owned());
                    fail(&page, request.id, error);
                }
                FetchChannels::WebSocket { event_sender, .. } => {
                    let _ = event_sender.send(WebSocketNetworkEvent::Fail);
                }
                FetchChannels::Prefetch => {}
            }
            return Err(reason);
        }

        let FetchChannels::ResponseMsg(page) = channels else {
            self.to_network(CoreResourceMsg::Fetch(request, channels));
            return Ok(());
        };
        if self.waiting_fetches.len() >= self.site.data().map_or(0, |_| FEW_WAITING)
            && self.real.waiting.load(Ordering::Relaxed) >= MOST_WAITING
        {
            let reason = "it has too many requests already";
            let error = NetworkError::ResourceLoadError(reason.to_owned());
            fail(&page, request.id, error);
            return Err(reason);
        }
        let counted = Running::new(&self.real.waiting);
        self.waiting_fetches.push_back((request, page, counted));
        self.start_waiting_fetches()
    }

    /// Counts a WebSocket until the network code lets go of its channel to the page, which it keeps
    /// for as long as the connection.
    fn count_socket(
        &self,
        page: &mut ProfiledCallback<WebSocketNetworkEvent>,
    ) -> Result<(), Refused> {
        let count = self.sockets.load(Ordering::Relaxed);
        if count >= MOST_SOCKETS || !self.may_start(count) {
            return Err("it has too many WebSockets already");
        }
        let counted = Arc::new([&self.sockets, &self.real.running].map(Running::new));
        look_and_pass_on(page, &self.later, move |_| {
            let _ = &counted;
        })
    }

    /// Whether the process can start another when it has `count`.
    fn may_start(&self, count: usize) -> bool {
        let most = if count < FEW_RUNNING && self.site.data().is_some() {
            MOST_WITH_FEW
        } else {
            MOST_RUNNING
        };
        self.real.running.load(Ordering::Relaxed) < most
    }

    fn may_start_request(&self) -> bool {
        self.may_start(self.answers.count())
    }

    fn start_waiting_fetches(&mut self) -> Result<(), Refused> {
        let mut result = Ok(());
        while !self.waiting_fetches.is_empty()
            && self.may_start_request()
            && let Some((request, page, _)) = self.waiting_fetches.pop_front()
        {
            let started = self
                .expect_answer(&request, page)
                .and_then(|channel| self.start_fetch(request, channel));
            result = result.and(started);
        }
        result
    }

    /// `channel` leads to [`Answers`], which has to hear of it if this fails.
    fn start_fetch(
        &self,
        request: RequestBuilder,
        channel: GenericCallback<FetchResponseMsg>,
    ) -> Result<(), Refused> {
        let id = request.id;
        let channels = FetchChannels::ResponseMsg(channel.clone());
        go_on(|| {
            self.to_network(CoreResourceMsg::Fetch(request, channels));
            Ok(())
        })
        .inspect_err(|_| fail(&channel, id, NetworkError::ConnectionFailure))
    }

    /// Loads something into the web cache that the page will probably ask for soon.
    fn prefetch(&mut self, mut request: RequestBuilder) -> Result<(), Refused> {
        request.url_list.clear();
        self.check_request(&mut request, &FetchChannels::Prefetch)?;
        if !self.may_start_request() {
            // The page will ask for it anyway.
            return Ok(());
        }
        let channel = self.answers.expect(&request, None).ok_or(TAKEN_ID)?;
        self.start_fetch(request, channel)
    }

    /// Returns a channel that looks at the answer of the network before `page` gets it.
    fn expect_answer(
        &self,
        request: &RequestBuilder,
        page: GenericCallback<FetchResponseMsg>,
    ) -> Result<GenericCallback<FetchResponseMsg>, Refused> {
        let channel = self.answers.expect(request, Some(page.clone()));
        channel.ok_or_else(|| {
            let error = NetworkError::ResourceLoadError(TAKEN_ID.to_owned());
            fail(&page, request.id, error);
            TAKEN_ID
        })
    }

    /// The page's own load was answered with another address.
    fn follow_redirect(
        &mut self,
        mut request: RequestBuilder,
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
        let Some(pipeline_id) = request.pipeline_id else {
            return refuse("there's no page to redirect");
        };
        let (mut answer, load_data) = match self.given_loads.redirect(&mut request, &self.site) {
            Ok(Redirect::Within(answer, load_data)) => (answer, load_data),
            Ok(Redirect::Away(load_data)) => {
                let redirect = CrossSiteRedirect {
                    pipeline_id,
                    load_data: *load_data,
                    request_id,
                    page,
                };
                self.tell_constellation(GateMessage::Redirect(
                    self.event_loop_id,
                    Box::new(redirect),
                ));
                return Ok(());
            }
            Ok(Redirect::Failed(error)) => {
                self.given_loads.fail(pipeline_id);
                fail(&page, request_id, error);
                return Ok(());
            }
            Err(reason) => return refuse(reason),
        };

        // The network code reads the address from this header, not from `location_url`.
        let Ok(value) = HeaderValue::from_str(load_data.url.as_str()) else {
            return refuse("the address isn't valid");
        };
        // The network code gives up on these without telling the page.
        if !load_data.url.username().is_empty() || load_data.url.password().is_some() {
            return refuse("the server sent it to an address with a password");
        }
        answer.headers.insert(LOCATION, value);
        if let Err(reason) = self.check_navigation(&mut request) {
            return refuse(reason);
        }
        let channel = self.expect_answer(&request, page)?;
        self.tell_constellation(GateMessage::Moved(
            self.event_loop_id,
            pipeline_id,
            load_data,
        ));
        self.to_network(CoreResourceMsg::FetchRedirect(request, answer, channel));
        Ok(())
    }

    fn check_request(
        &mut self,
        request: &mut RequestBuilder,
        channels: &FetchChannels,
    ) -> Result<(), Refused> {
        let is_web_socket = matches!(request.mode, RequestMode::WebSocket { .. });
        if is_web_socket != matches!(channels, FetchChannels::WebSocket { .. }) {
            return Err("its kind doesn't fit its channels");
        }
        if request.mode == RequestMode::Navigate {
            self.given_loads.start(request)?;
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
        // The network code relies on this.
        if client_origin.is_some_and(|origin| *origin != request.origin)
            && request.origin != Origin::Client
        {
            return Err("it says two different things about where it's from");
        }
        // A style sheet names itself, and it can be from another site. The other site then hears
        // of no page at all, because it couldn't tell whether the name is true.
        if let Referrer::Client(page) | Referrer::ReferrerUrl(page) = &request.referrer
            && !self.site.may_be_referrer(page)
        {
            request.referrer = Referrer::NoReferrer;
        }

        let url = request.url.url();
        if is_web_socket != matches!(url.scheme(), "ws" | "wss") {
            return Err("its kind doesn't fit its address");
        }
        // Honest pages give the same address twice, and only the first one is checked.
        if let RequestMode::WebSocket { original_url, .. } = &mut request.mode {
            *original_url = url.clone();
        }
        if url.scheme() == "blob" {
            self.check_data_of(&url)?;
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

    fn check_navigation(&mut self, request: &mut RequestBuilder) -> Result<(), Refused> {
        self.clean_request(request)?;
        if matches!(request.url.scheme(), "ws" | "wss") {
            return Err("there are no pages at this kind of address");
        }
        // The browser may have to warn the person there.
        if request.target_webview_id.is_none() {
            return Err("it doesn't say which tab it's for");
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
    fn clean_request(&mut self, request: &mut RequestBuilder) -> Result<(), Refused> {
        // The answer to TRACE can show cookies that are only for servers.
        if is_forbidden_method(request.method.as_str().as_bytes()) {
            return Err("pages can't send this kind of request");
        }
        for url in std::iter::once(&request.url).chain(&request.url_list) {
            self.clean_blob(url)?;
        }
        self.check_address(&request.url)?;
        // The addresses that led here. Each of them was loaded by this process, or by one before
        // it, because a redirect to another site starts over.
        if request.url_list.len() > MOST_HOPS
            || !request.url_list.iter().all(|url| self.site.may_show(url))
        {
            return Err("it doesn't say truthfully how it got here");
        }
        // The browser asks for a password in this tab. A page that has just closed can still send
        // something, but not ask.
        let is_own_tab = |tab| self.real.pages.has_page_in(self.event_loop_id, tab);
        request.target_webview_id = request.target_webview_id.filter(|tab| is_own_tab(*tab));
        // What is still being sent when a page closes counts for that page.
        let is_own_page = |page| self.real.pages.has_page(self.event_loop_id, page);
        request.pipeline_id = request.pipeline_id.filter(|page| is_own_page(*page));
        request.keep_alive &= request.pipeline_id.is_some();
        // The network code would give the answer to any request that names it, without asking
        // whether it may have it.
        request.preload_id = None;
        let partition = self.partition(request);
        // Requests for the icon of a page come without a client.
        let client = request.client.get_or_insert_with(|| RequestClient {
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: request.origin.clone(),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: None,
        });
        client.preloaded_resources.clear();
        client.network_partition_key = Some(partition);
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

    /// The part of the web cache for a request, by the main page of its tab. The network code
    /// parts it again by the origin that asks, which `check_request` looks at.
    fn partition(&self, request: &RequestBuilder) -> NetworkSite {
        // For a page load, this is the origin of the page that started it.
        let client_origin = request.client.as_ref().map(|client| &client.origin);
        if request.mode != RequestMode::Navigate
            && [Some(&request.origin), client_origin]
                .into_iter()
                .flatten()
                .any(Origin::is_opaque)
        {
            return self.own_partition.clone();
        }
        let (page, tab) = (request.pipeline_id, request.target_webview_id);
        let top_site = self.real.pages.top_site(self.event_loop_id, page, tab);
        match top_site {
            // Sites are the same for http and https here, and a page can be sent on from one to
            // the other. The origin that asks has a scheme, so what they load is still apart.
            Some((host, is_apart)) => NetworkSite::Tuple {
                scheme: if is_apart { APART } else { "" }.to_owned(),
                host,
            },
            None => self.own_partition.clone(),
        }
    }

    /// The network code also knows addresses that are only for the browser itself, and very long
    /// names keep it busy.
    fn check_address(&self, url: &ServoUrl) -> Result<(), Refused> {
        if url.domain().is_some_and(is_name_too_long) {
            return Err("no server can have a name that is this long");
        }
        match url.scheme() {
            "http" | "https" | "ws" | "wss" | "data" | "blob" => Ok(()),
            "about" if url.path() == "blank" => Ok(()),
            "file" if self.site.may_read_file(url) => Ok(()),
            "file" => Err("pages can't read other local files"),
            _ => Err("websites can't load this kind of address"),
        }
    }

    fn clean_blob(&mut self, url: &UrlWithBlobClaim) -> Result<(), Refused> {
        let Some(token) = url.token() else {
            return Ok(());
        };
        // From here on the token isn't the process's any more: it ends together with `url`.
        if token.disowned {
            return Err("it has a token that nobody would end");
        }
        self.let_go_of_token(token.file_id, token.token)?;
        // Passing the token on asks for a new one through these, so they must be real.
        *token.communicator.lock() = BlobTokenCommunicator {
            revoke_sender: self.real.blob_tokens.clone(),
            refresh_token_sender: self.real.blob_tokens.clone(),
        };
        self.check_origin(&token.origin)
    }

    fn client_storage(&mut self, mut message: ClientStorageThreadMessage) -> Result<(), Refused> {
        let real = self.real.storage.client_storage_handle();
        match message {
            ClientStorageThreadMessage::ObtainBottleMap {
                storage_type,
                webview,
                storage_identifier,
                origin,
                sender,
            } => {
                // `localStorage` and `sessionStorage` don't ask for their areas here.
                ensure_used(match storage_identifier {
                    StorageIdentifier::IndexedDB => pref!(dom_indexeddb_enabled),
                    StorageIdentifier::Caches => pref!(dom_serviceworker_enabled),
                    _ => false,
                })?;
                self.check_storage(webview, &origin)?;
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
            ClientStorageThreadMessage::Persisted {
                ref origin,
                ref mut sender,
            }
            | ClientStorageThreadMessage::Persist {
                ref origin,
                ref mut sender,
                ..
            } => {
                ensure_used(pref!(dom_storage_manager_api_enabled))?;
                self.check_storage(None, origin)?;
                self.pass_on(sender)?;
            }
            ClientStorageThreadMessage::Estimate {
                ref origin,
                ref mut sender,
            } => {
                ensure_used(pref!(dom_storage_manager_api_enabled))?;
                self.check_storage(None, origin)?;
                self.pass_on(sender)?;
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
        ensure_used(pref!(dom_indexeddb_enabled))?;
        let mut answer = None;
        match &mut message {
            IndexedDBThreadMsg::Sync(operation) => answer = self.indexed_db_sync(operation)?,
            IndexedDBThreadMsg::Async(origin, .., operation) => {
                self.check_storage(None, origin)?;
                self.indexed_db_async(operation)?;
            }
            IndexedDBThreadMsg::AsyncSchemaOperation {
                origin, operation, ..
            } => {
                self.check_storage(None, origin)?;
                self.indexed_db_schema(operation)?;
            }
            IndexedDBThreadMsg::EngineTxnBatchComplete { .. }
            | IndexedDBThreadMsg::CollectMemoryReport(_) => return Err(BROWSER_ONLY),
        }
        let _ = GenericSend::send(&self.real.storage, message);
        if let Some(answer) = answer {
            answer();
        }
        Ok(())
    }

    fn indexed_db_sync(
        &mut self,
        operation: &mut SyncOperation,
    ) -> Result<Option<PassOn>, Refused> {
        match operation {
            SyncOperation::OpenDatabase(page, origin, _, _, _, area) => {
                self.check_storage(None, origin)?;
                self.clean_area(area)?;
                self.pass_on(page)?;
            }
            SyncOperation::DeleteDatabase(page, origin, _, area, _) => {
                self.check_storage(None, origin)?;
                self.clean_area(area)?;
                self.pass_on(page)?;
            }
            SyncOperation::AbortPendingUpgrades {
                origin, proxy_map, ..
            } => {
                self.check_storage(None, origin)?;
                self.clean_area(proxy_map)?;
            }
            SyncOperation::GetDatabases(page, origin) => {
                self.check_storage(None, origin)?;
                self.pass_on(page)?;
            }
            SyncOperation::Commit(page, origin, ..) | SyncOperation::Abort(page, origin, ..) => {
                self.check_storage(None, origin)?;
                self.pass_on(page)?;
            }
            SyncOperation::GetObjectStore(page, origin, ..) => {
                self.check_storage(None, origin)?;
                return stand_between(page).map(Some);
            }
            SyncOperation::UpgradeVersion(page, origin, ..)
            | SyncOperation::Version(page, origin, _)
            | SyncOperation::CreateTransaction {
                sender: page,
                origin,
                ..
            } => {
                self.check_storage(None, origin)?;
                return stand_between(page).map(Some);
            }
            SyncOperation::UpgradeTransactionFinished { origin, .. }
            | SyncOperation::RequestHandled { origin, .. }
            | SyncOperation::TxnMaybeCommit { origin, .. }
            | SyncOperation::TransactionFinished { origin, .. }
            | SyncOperation::CloseDatabase(origin, ..)
            | SyncOperation::NotifyEndOfVersionChange { origin, .. } => {
                self.check_storage(None, origin)?;
            }
            SyncOperation::Exit(_) => return Err(BROWSER_ONLY),
        }
        Ok(None)
    }

    fn indexed_db_async(&self, operation: &mut AsyncOperation) -> Result<(), Refused> {
        match operation {
            AsyncOperation::ReadOnly(operation) => match operation {
                AsyncReadOnlyOperation::GetKey { callback, .. } => self.pass_on(callback),
                AsyncReadOnlyOperation::GetItem { callback, .. } => self.pass_on(callback),
                AsyncReadOnlyOperation::GetAllKeys { callback, .. } => self.pass_on(callback),
                AsyncReadOnlyOperation::GetAllItems { callback, .. } => self.pass_on(callback),
                AsyncReadOnlyOperation::Count { callback, .. } => self.pass_on(callback),
                AsyncReadOnlyOperation::Iterate { callback, .. } => self.pass_on(callback),
            },
            AsyncOperation::ReadWrite(operation) => match operation {
                AsyncReadWriteOperation::PutItem { callback, .. } => self.pass_on(callback),
                AsyncReadWriteOperation::RemoveItem { callback, .. }
                | AsyncReadWriteOperation::Clear(callback) => self.pass_on(callback),
            },
            AsyncOperation::Schema(operation) => self.indexed_db_schema(operation),
        }
    }

    fn indexed_db_schema(&self, operation: &mut AsyncSchemaOperation) -> Result<(), Refused> {
        match operation {
            AsyncSchemaOperation::CreateIndex { callback, .. }
            | AsyncSchemaOperation::RenameIndex { callback, .. }
            | AsyncSchemaOperation::DeleteIndex { callback, .. }
            | AsyncSchemaOperation::CreateObjectStore { callback, .. }
            | AsyncSchemaOperation::DeleteObjectStore { callback } => self.pass_on(callback),
        }
    }

    fn web_storage(&mut self, mut message: WebStorageThreadMsg) -> Result<(), Refused> {
        let answer = match &mut message {
            WebStorageThreadMsg::Length(page, _, tab, origin) => {
                self.check_storage(Some(*tab), origin)?;
                stand_between(page)
            }
            WebStorageThreadMsg::Keys(page, _, tab, origin) => {
                self.check_storage(Some(*tab), origin)?;
                stand_between(page)
            }
            WebStorageThreadMsg::Key(page, _, tab, origin, _)
            | WebStorageThreadMsg::GetItem(page, _, tab, origin, _)
            | WebStorageThreadMsg::RemoveItem(page, _, tab, origin, _) => {
                self.check_storage(Some(*tab), origin)?;
                stand_between(page)
            }
            WebStorageThreadMsg::SetItem(page, _, tab, origin, ..) => {
                self.check_storage(Some(*tab), origin)?;
                stand_between(page)
            }
            WebStorageThreadMsg::Clear(page, _, tab, origin) => {
                self.check_storage(Some(*tab), origin)?;
                stand_between(page)
            }
            WebStorageThreadMsg::Clone { sender, src, dest } => {
                let claims = &self.real.claims;
                if !claims.may_copy_session(self.event_loop_id, *src, *dest) {
                    return Err("it hasn't just opened this tab");
                }
                stand_between(sender)
            }
            WebStorageThreadMsg::ListOrigins(..)
            | WebStorageThreadMsg::ClearDataForSites(..)
            | WebStorageThreadMsg::CollectMemoryReport(_)
            | WebStorageThreadMsg::Exit(_) => return Err(BROWSER_ONLY),
        }?;
        let _ = GenericSend::send(&self.real.storage, message);
        answer();
        Ok(())
    }

    fn cache_storage(&mut self, mut message: CacheStorageThreadMessage) -> Result<(), Refused> {
        // Pages have the Cache API together with service workers.
        ensure_used(pref!(dom_serviceworker_enabled))?;
        match &mut message {
            CacheStorageThreadMessage::HasCache {
                callback,
                proxy,
                origin,
                ..
            }
            | CacheStorageThreadMessage::OpenCache {
                callback,
                proxy,
                origin,
                ..
            }
            | CacheStorageThreadMessage::DeleteCache {
                callback,
                proxy,
                origin,
                ..
            } => {
                self.check_storage(None, origin)?;
                self.clean_area(proxy)?;
                self.pass_on(callback)?;
            }
            CacheStorageThreadMessage::Keys {
                callback, origin, ..
            } => {
                self.check_storage(None, origin)?;
                self.pass_on(callback)?;
            }
            CacheStorageThreadMessage::Exit(_) => return Err(BROWSER_ONLY),
        }
        let _ = GenericSend::send(&self.real.storage, message);
        Ok(())
    }
}

/// Honest pages don't have what a preference turns off, so only a taken-over process asks for it.
fn ensure_used(is_on: bool) -> Result<(), Refused> {
    is_on.then_some(()).ok_or(NOT_USED)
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
pub(crate) fn has_simple_type(headers: &HeaderMap) -> bool {
    let simple = [
        "application/x-www-form-urlencoded",
        "multipart/form-data",
        "text/plain",
    ];
    has_only_types(headers, &simple)
}

/// Whether the body has one of the types that the browser reports problems with.
fn has_report_type(headers: &HeaderMap) -> bool {
    has_only_types(
        headers,
        &["application/csp-report", "application/reports+json"],
    )
}

/// A taken-over page can send several types, and servers differ in which one they take.
fn has_only_types(headers: &HeaderMap, allowed: &[&str]) -> bool {
    headers.get_all(CONTENT_TYPE).iter().all(|value| {
        let value = value.to_str().unwrap_or("unreadable");
        let essence = value.split(';').next().unwrap_or_default().trim();
        allowed
            .iter()
            .any(|name| name.eq_ignore_ascii_case(essence))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    use content_security_policy::sandboxing_directive::SandboxingFlagSet;
    use embedder_traits::{FilePickerRequest, GenericEmbedderProxy, SelectedFile};
    use http::HeaderValue;
    use http::header::SET_COOKIE;
    use net::blocker::{Blocker, Later};
    use net::filemanager_thread::FileManager;
    use net_traits::blob_url_store::{BlobBuf, BlobResolver};
    use net_traits::http_status::HttpStatus;
    use net_traits::request::{PreloadId, PreloadKey, PreloadedResources};
    use net_traits::response::ResponseInit;
    use net_traits::{FetchMetadata, Metadata};
    use servo_base::Epoch;
    use servo_base::generic_channel::GenericReceiver;
    use servo_base::id::{
        BroadcastChannelRouterId, BrowsingContextId, Index, MessagePortId, MessagePortRouterId,
        PainterId, PipelineNamespace, PipelineNamespaceId, TEST_BROWSING_CONTEXT_ID,
        TEST_PIPELINE_ID, TEST_SCRIPT_EVENT_LOOP_ID, TEST_WEBVIEW_ID,
    };
    use servo_config::prefs::{self, Preferences};
    use servo_constellation_traits::{IFrameSizeMsg, LoadOrigin, WindowSizeType};
    use servo_constellation_traits::{NavigationHistoryBehavior, TargetSnapshotParams};
    use servo_url::{Host, MutableOrigin};
    use storage_traits::client_storage::StorageType;
    use storage_traits::webstorage_thread::WebStorageType;
    use url::Url;
    use uuid::Uuid;

    use super::*;
    use crate::{embedder_messages, paint_messages};

    const OWN: &str = "https://a.example/page";
    const OTHER: &str = "https://b.example/page";
    const OWN_NAMESPACE: PipelineNamespaceId = PipelineNamespaceId(77);

    /// A checkpoint for a page of [`OWN`]. The tests are both the page and the browser.
    struct Between {
        page: GatedChannels,
        given_loads: GivenLoads,
        network: GenericReceiver<CoreResourceMsg>,
        client_storage: GenericReceiver<ClientStorageThreadMessage>,
        indexed_db: GenericReceiver<IndexedDBThreadMsg>,
        web_storage: GenericReceiver<WebStorageThreadMsg>,
        cache_storage: GenericReceiver<CacheStorageThreadMessage>,
        constellation: Receiver<GateMessage>,
        canvases: GenericReceiver<ScriptToConstellationMessage>,
        claims: Claims,
        pages: PaintRules,
        running: Arc<AtomicUsize>,
        waiting: Arc<AtomicUsize>,
    }

    fn url(address: &str) -> ServoUrl {
        ServoUrl::parse(address).unwrap()
    }

    fn origin(address: &str) -> ImmutableOrigin {
        url(address).origin()
    }

    fn between() -> Between {
        between_for(&LoadData::new_for_new_unrelated_webview(url(OWN)))
    }

    /// A checkpoint for the process that this load gets, with the page for it.
    fn between_for(load_data: &LoadData) -> Between {
        let site = Site::for_load(load_data);
        let (network_sender, network) = generic_channel::channel().unwrap();
        let (client_storage_sender, client_storage) = generic_channel::channel().unwrap();
        let (indexed_db_sender, indexed_db) = generic_channel::channel().unwrap();
        let (web_storage_sender, web_storage) = generic_channel::channel().unwrap();
        let (cache_storage_sender, cache_storage) = generic_channel::channel().unwrap();
        let (constellation_sender, constellation) = unbounded();
        let (canvas_sender, canvases) = generic_channel::channel().unwrap();
        let [running, waiting]: [Arc<AtomicUsize>; 2] = Default::default();
        let claims = Claims::default();
        claims.add_namespace(OWN_NAMESPACE, TEST_SCRIPT_EVENT_LOOP_ID);
        let (pages, _) = paint_messages::tests::rules();
        let _paint = pages
            .start(TEST_SCRIPT_EVENT_LOOP_ID, &site, |_| ())
            .unwrap();
        pages.page_opened(
            TEST_PIPELINE_ID,
            TEST_SCRIPT_EVENT_LOOP_ID,
            TEST_WEBVIEW_ID,
            None,
        );
        let real = RealChannels {
            blob_tokens: network_sender.clone(),
            claims: claims.clone(),
            pages: pages.clone(),
            is_private: false,
            running: running.clone(),
            waiting: waiting.clone(),
            resources: ResourceThreads::new(network_sender),
            storage: StorageThreads::new(
                client_storage_sender,
                indexed_db_sender,
                web_storage_sender,
                cache_storage_sender,
            ),
            constellation: constellation_sender,
            canvases: Some(canvas_sender),
        };
        let given_loads = GivenLoads::default();
        Between {
            running,
            waiting,
            page: start(TEST_SCRIPT_EVENT_LOOP_ID, site, given_loads.clone(), real).unwrap(),
            given_loads,
            network,
            client_storage,
            indexed_db,
            web_storage,
            cache_storage,
            constellation,
            canvases,
            claims,
            pages,
        }
    }

    impl Between {
        /// What the network code gets when the page sends `message`, if anything.
        fn network(&self, message: CoreResourceMsg) -> Option<CoreResourceMsg> {
            // This one always arrives, so if it's the first, `message` wasn't let through.
            let end = RequestId::default();
            self.page.resources.core_thread.send(message).unwrap();
            self.page
                .resources
                .core_thread
                .send(CoreResourceMsg::Cancel(vec![end]))
                .unwrap();
            loop {
                match self.network.recv().unwrap() {
                    CoreResourceMsg::Cancel(ids) if ids == [end] => return None,
                    // From an earlier call.
                    CoreResourceMsg::Cancel(_) => {}
                    message => return Some(message),
                }
            }
        }

        /// Lets the page load `address`, and the network answer with `redirect`.
        fn load_and_redirect(&self, load_data: &LoadData, status: u16, location: &str) {
            self.given_loads.give(TEST_PIPELINE_ID, load_data);
            let request = page_load(OWN);
            let id = request.id;
            let (network, _answers) = asked(self, request).unwrap();
            answer_with_redirect(&network, id, load_data.url.as_str(), status, location);
        }

        /// The page follows the redirect that it was sent.
        fn follow(&self) -> Option<CoreResourceMsg> {
            // A taken-over page can claim any answer.
            self.network(CoreResourceMsg::FetchRedirect(
                page_load(OTHER),
                redirect_to("https://a.example/made-up"),
                page_callback(),
            ))
        }

        fn redirected_load(&self) -> LoadData {
            match self.constellation.recv().unwrap() {
                GateMessage::Redirect(_, redirect) => {
                    assert_eq!(redirect.pipeline_id, TEST_PIPELINE_ID);
                    redirect.load_data
                }
                GateMessage::Moved(_, page, load_data) => {
                    assert_eq!(page, TEST_PIPELINE_ID);
                    *load_data
                }
                _ => panic!("expected the redirect"),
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

    fn page_callback() -> GenericCallback<FetchResponseMsg> {
        match page_channel().0 {
            FetchChannels::ResponseMsg(page) => page,
            _ => unreachable!(),
        }
    }

    fn answer_with_redirect(
        channel: &GenericCallback<FetchResponseMsg>,
        id: RequestId,
        from: &str,
        status: u16,
        to: &str,
    ) {
        let mut answer = Metadata::default(url(from));
        answer.status = HttpStatus::new_raw(status, vec![]);
        answer.location_url = Some(Ok(url(to)));
        let answer = Ok(FetchMetadata::Unfiltered(answer));
        channel
            .send(FetchResponseMsg::ProcessResponse(id, answer))
            .unwrap();
    }

    /// A load of `address` that was started by a page at `from`.
    fn load(from: &str, address: &str) -> LoadData {
        let mut load_data = LoadData::new_for_new_unrelated_webview(url(address));
        load_data.load_origin = LoadOrigin::Script(MutableOrigin::new(origin(from)).snapshot());
        load_data
    }

    fn started_by(load_data: &LoadData) -> &ImmutableOrigin {
        match &load_data.load_origin {
            LoadOrigin::Script(origin) => origin.immutable(),
            _ => panic!("the page started this load"),
        }
    }

    fn request(address: &str, mode: RequestMode) -> RequestBuilder {
        let address = UrlWithBlobClaim::from_url_without_having_claimed_blob(url(address));
        RequestBuilder::new(None, address, Referrer::NoReferrer)
            .origin(origin(OWN))
            .mode(mode)
    }

    fn page_load(address: &str) -> RequestBuilder {
        let client = RequestClient {
            preloaded_resources: PreloadedResources::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin(OTHER)),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: None,
        };
        let mut request = request(address, RequestMode::Navigate)
            .client(client)
            .redirect_mode(RedirectMode::Manual)
            .pipeline_id(Some(TEST_PIPELINE_ID));
        request.target_webview_id = Some(TEST_WEBVIEW_ID);
        request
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

    /// Says what it was asked.
    struct Asked;

    impl Blocker for Asked {
        fn blocks(&self, _: &blocker::Load) -> bool {
            false
        }

        fn hidden_fields(&self, _: &blocker::Load) -> &'static [&'static str] {
            &[]
        }

        fn is_dangerous(&self, _: Option<WebViewId>, _: &Url) -> Option<Later> {
            None
        }

        fn style(&self, top_site: Option<&Host>, page: &Url, names: Option<&[String]>) -> Style {
            Style {
                rules: format!("{top_site:?} {page} {:?}", names.map(<[_]>::len)),
                needs_names: true,
            }
        }
    }

    #[test]
    fn a_process_waits_while_too_many_of_its_messages_do() {
        let (count, seen) = unbounded();
        let mut sent = 0;
        let messages = read_in_turn(move || {
            sent += 1;
            count.send(sent).unwrap();
            Ok(sent)
        })
        .unwrap();
        // One more is on its way.
        let read = || {
            let long = Duration::from_millis(200);
            std::iter::from_fn(|| seen.recv_timeout(long).ok()).last()
        };
        assert_eq!(read(), Some(MOST_UNREAD + 1));
        assert_eq!(messages.recv().unwrap().unwrap(), 1);
        assert_eq!(read(), Some(MOST_UNREAD + 2));
    }

    #[test]
    fn a_page_only_learns_what_to_hide_on_its_own_site() {
        blocker::block_with(&Asked);
        let between = between();
        let ask = |address, names: Option<usize>| {
            let (sender, answer) = generic_channel::channel().unwrap();
            let names = names.map(|count| vec![".a".to_owned(); count]);
            let message = ScriptToConstellationMessage::GetHidingStyle(url(address), names, sender);
            let message = (TEST_WEBVIEW_ID, TEST_PIPELINE_ID, message);
            between.page.script.send(message).unwrap();
            answer.recv().unwrap()
        };
        let own = |names| (format!("Some(Domain(\"a.example\")) {OWN} {names}"), true);
        let nothing = (String::new(), false);
        assert_eq!(ask(OWN, None), own("None"));
        assert_eq!(ask(OWN, Some(MOST_NAMES)), own("Some(10000)"));
        assert_eq!(ask(OWN, Some(MOST_NAMES + 1)), nothing);
        assert_eq!(ask(OTHER, None), nothing);
        assert_eq!(ask(OTHER, Some(1)), nothing);
    }

    #[test]
    fn the_network_code_hears_whose_tab_asks_for_cookies() {
        let between = between();
        let asked = |page: &str| {
            let (sender, _answer) = generic_channel::channel().unwrap();
            let address = url(&format!("{OWN}#{page}"));
            let source = CookieSource::NonHTTP;
            let ask = CoreResourceMsg::GetCookieStringForUrl(address.clone(), sender, source);
            let set = CoreResourceMsg::SetCookiesForUrl(address, vec![], source);
            let fragment = |message| match between.network(message) {
                Some(
                    CoreResourceMsg::GetCookieStringForUrl(url, ..)
                    | CoreResourceMsg::SetCookiesForUrl(url, ..),
                ) => url.fragment().map(str::to_owned),
                _ => panic!("expected the message"),
            };
            [ask, set].map(fragment)
        };
        assert_eq!(asked("unknown"), [None, None]);

        // Now it also has a frame in a page of another site.
        let other_process = ScriptEventLoopId::new();
        let site = Site::for_origin(&origin(OTHER));
        let _paint = between.pages.start(other_process, &site, |_| ()).unwrap();
        let [main_page, frame] = [1, 2].map(|number| PipelineId {
            namespace_id: PipelineNamespaceId(1),
            index: Index::new(number).unwrap(),
        });
        let (pages, tab, process) = (&between.pages, TEST_WEBVIEW_ID, TEST_SCRIPT_EVENT_LOOP_ID);
        pages.page_opened(main_page, other_process, tab, None);
        pages.page_opened(frame, process, tab, Some(main_page));
        let mark = || Some(IN_OTHER_SITE.to_owned());
        assert_eq!(asked(&TEST_PIPELINE_ID.to_string()), [None, None]);
        assert_eq!(asked(&frame.to_string()), [mark(), mark()]);
        // This one isn't in the process.
        assert_eq!(asked(&main_page.to_string()), [None, None]);
        pages.page_closed(TEST_PIPELINE_ID, paint_api::PipelineExitSource::Script);
        pages.page_closed(
            TEST_PIPELINE_ID,
            paint_api::PipelineExitSource::Constellation,
        );
        assert_eq!(asked("unknown"), [mark(), mark()]);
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
    fn other_sites_are_asked_about_each_type_of_a_body() {
        let between = between();
        let post = |mode, types: [&'static str; 2]| {
            let types = types.map(|value| (CONTENT_TYPE, HeaderValue::from_static(value)));
            let headers = HeaderMap::from_iter(types);
            assert_eq!(headers.len(), 2);
            let request = request(OTHER, mode).method(Method::POST).headers(headers);
            between.fetch(request)
        };
        for simple in ["text/plain", "application/csp-report"] {
            let types = [simple, "application/json"];
            assert!(post(RequestMode::CorsMode, types).unwrap().unsafe_request);
            assert!(post(RequestMode::NoCors, types).is_none());
        }
    }

    #[test]
    fn pages_cant_send_methods_that_show_cookies() {
        let between = between();
        for method in [Method::TRACE, Method::CONNECT] {
            for mode in [RequestMode::SameOrigin, RequestMode::CorsMode] {
                assert!(
                    between
                        .fetch(request(OWN, mode).method(method.clone()))
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn a_process_only_loads_pages_that_it_was_given() {
        let between = between();
        assert!(between.fetch(page_load(OWN)).is_none());

        let mut load_data = load(OTHER, OWN);
        load_data.referrer = Referrer::ReferrerUrl(url("https://b.example"));
        let give = |load_data| between.given_loads.give(TEST_PIPELINE_ID, load_data);
        give(&load_data);
        let mut request = page_load("https://a.example/other")
            .method(Method::DELETE)
            .url_list(vec![
                UrlWithBlobClaim::from_url_without_having_claimed_blob(url(OTHER)),
            ]);
        request
            .headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        request
            .headers
            .insert(ACCEPT, HeaderValue::from_static("text/html"));
        let passed = between.fetch(request).unwrap().build();
        assert_eq!(passed.current_url(), url(OWN));
        assert_eq!(passed.method, Method::GET);
        assert_eq!(passed.headers.len(), 1);
        assert_eq!(passed.referrer, load_data.referrer);
        assert_eq!(passed.origin, Origin::Origin(origin(OTHER)));
        // It gets each page once.
        assert!(between.fetch(page_load(OWN)).is_none());

        // The browser couldn't warn the person in the right tab.
        give(&load_data);
        let mut without_tab = page_load(OWN);
        without_tab.target_webview_id = None;
        assert!(between.fetch(without_tab).is_none());

        // Otherwise the network code would go to another site by itself.
        give(&load_data);
        let follows = page_load(OWN).redirect_mode(RedirectMode::Follow);
        assert!(between.fetch(follows).is_none());

        give(&load(OWN, OTHER));
        let (channel, answers) = page_channel();
        let refused = CoreResourceMsg::Fetch(page_load(OTHER), channel);
        assert!(between.network(refused).is_none());
        let answer = answers.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(
            answer,
            FetchResponseMsg::ProcessResponse(_, Err(_))
        ));
    }

    /// The channel that the network code gets for the answer to `request`.
    fn asked(
        between: &Between,
        request: RequestBuilder,
    ) -> Option<(
        GenericCallback<FetchResponseMsg>,
        Receiver<FetchResponseMsg>,
    )> {
        let (channel, answers) = page_channel();
        match between.network(CoreResourceMsg::Fetch(request, channel))? {
            CoreResourceMsg::Fetch(_, FetchChannels::ResponseMsg(network)) => {
                Some((network, answers))
            }
            _ => panic!("expected a request"),
        }
    }

    fn body(id: RequestId, size: usize) -> FetchResponseMsg {
        FetchResponseMsg::ProcessResponseChunk(id, vec![b' '; size].into())
    }

    fn end(id: RequestId) -> FetchResponseMsg {
        let timing = ResourceFetchTiming::new(ResourceTimingType::Resource);
        FetchResponseMsg::ProcessResponseEOF(id, Ok(()), timing)
    }

    fn next(answers: &Receiver<FetchResponseMsg>) -> FetchResponseMsg {
        answers.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    #[test]
    fn answers_reach_the_right_page_without_cookies() {
        let between = between();
        between.given_loads.give(TEST_PIPELINE_ID, &load(OWN, OWN));
        let requests = [
            request(OWN, RequestMode::CorsMode),
            request(OWN, RequestMode::NoCors),
            page_load(OWN),
        ];
        let ids = requests.each_ref().map(|request| request.id);
        let channels = requests.map(|request| asked(&between, request).unwrap());
        // The network code uses any of the channels, because they are the same one.
        for id in ids {
            let mut metadata = Metadata::default(url(OWN));
            let cookie = [(SET_COOKIE, HeaderValue::from_static("secret=1"))];
            metadata.headers = Some(hyper_serde::Serde(HeaderMap::from_iter(cookie)));
            let answer = Ok(FetchMetadata::Unfiltered(metadata));
            let network = &channels[0].0;
            network
                .send(FetchResponseMsg::ProcessResponse(id, answer))
                .unwrap();
            network.send(end(id)).unwrap();
        }
        for ((_, answers), expected) in channels.iter().zip(ids) {
            let FetchResponseMsg::ProcessResponse(id, Ok(answer)) = next(answers) else {
                panic!("expected an answer");
            };
            assert_eq!(id, expected);
            assert!(answer.metadata().headers.as_ref().unwrap().is_empty());
            assert!(matches!(
                next(answers),
                FetchResponseMsg::ProcessResponseEOF(..)
            ));
            assert!(answers.try_recv().is_err());
        }
    }

    #[test]
    fn two_requests_cannot_share_an_answer() {
        let between = between();
        let first = request(OWN, RequestMode::NoCors);
        let id = first.id;
        let second = first.clone();
        let (network, _answers) = asked(&between, first).unwrap();
        assert!(asked(&between, second.clone()).is_none());
        network.send(end(id)).unwrap();
        assert!(asked(&between, second).is_some());

        // A redirect can come before the first answer ends, but honest pages use a new id for it.
        for (same_id, passes) in [(true, false), (false, true)] {
            between.given_loads.give(TEST_PIPELINE_ID, &load(OWN, OWN));
            let page = page_load(OWN);
            let (network, _answers) = asked(&between, page.clone()).unwrap();
            answer_with_redirect(&network, page.id, OWN, 302, OWN);
            let next = if same_id { page } else { page_load(OWN) };
            let redirect = CoreResourceMsg::FetchRedirect(next, redirect_to(OWN), page_callback());
            assert_eq!(between.network(redirect).is_some(), passes);
        }
    }

    #[test]
    fn a_page_that_takes_no_answers_only_holds_up_itself() {
        let between = between();
        let (let_go, held_up) = unbounded::<()>();
        let (sender, answers) = unbounded();
        let page = GenericCallback::new(move |message| {
            // Until the test drops the other end.
            let _ = held_up.recv();
            let _ = sender.send(message.unwrap());
        });
        let request = request(OWN, RequestMode::CorsMode);
        let id = request.id;
        let channels = FetchChannels::ResponseMsg(page.unwrap());
        let Some(CoreResourceMsg::Fetch(_, FetchChannels::ResponseMsg(network))) =
            between.network(CoreResourceMsg::Fetch(request, channels))
        else {
            panic!("expected the request");
        };

        let answer = Ok(FetchMetadata::Unfiltered(Metadata::default(url(OWN))));
        network
            .send(FetchResponseMsg::ProcessResponse(id, answer))
            .unwrap();
        for _ in 0..300 {
            network.send(body(id, 1024 * 1024)).unwrap();
        }
        loop {
            match between.network.recv().unwrap() {
                CoreResourceMsg::Cancel(ids) if ids == [id] => break,
                // From `network`.
                CoreResourceMsg::Cancel(_) => {}
                _ => panic!("expected the end of the request"),
            }
        }
        network.send(end(id)).unwrap();
        drop(let_go);

        let mut size = 0;
        loop {
            match next(&answers) {
                FetchResponseMsg::ProcessResponseChunk(_, chunk) => size += chunk.len(),
                FetchResponseMsg::ProcessResponseEOF(_, result, _) => {
                    assert_eq!(result, Err(NetworkError::DecompressionError));
                    break;
                }
                _ => {}
            }
        }
        assert!(size <= 100 * 1024 * 1024);
        assert!(answers.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn too_many_requests_wait_for_their_turn() {
        let between = between();
        let new = || request(OWN, RequestMode::NoCors);
        let first = new();
        let first_id = first.id;
        let (network, _answers) = asked(&between, first).unwrap();
        for _ in 1..MOST_RUNNING {
            assert!(between.fetch(new()).is_some());
        }
        let (cancelled, waits) = (new(), new());
        let (cancelled_id, waits_id) = (cancelled.id, waits.id);
        let (channel, answers) = page_channel();
        let fetch = CoreResourceMsg::Fetch(cancelled, channel);
        assert!(between.network(fetch).is_none());
        assert!(between.fetch(waits).is_none());

        between.network(CoreResourceMsg::Cancel(vec![cancelled_id]));
        assert!(matches!(
            next(&answers),
            FetchResponseMsg::ProcessResponse(_, Err(NetworkError::LoadCancelled))
        ));
        network.send(end(first_id)).unwrap();
        let CoreResourceMsg::Fetch(started, _) = between.network.recv().unwrap() else {
            panic!("expected the request that waited");
        };
        assert_eq!(started.id, waits_id);

        for _ in 0..MOST_WAITING {
            assert!(between.fetch(new()).is_none());
        }
        let is_refused = |between: &Between| {
            let (channel, answers) = page_channel();
            let fetch = CoreResourceMsg::Fetch(new(), channel);
            assert!(between.network(fetch).is_none());
            let answer = answers.try_recv();
            matches!(answer, Ok(FetchResponseMsg::ProcessResponse(_, Err(_))))
        };
        assert!(is_refused(&between));

        // They count for all processes, but each one can have a few.
        assert_eq!(between.waiting.load(Ordering::Relaxed), MOST_WAITING);
        let between = self::between();
        between.running.store(MOST_WITH_FEW, Ordering::Relaxed);
        between.waiting.store(MOST_WAITING, Ordering::Relaxed);
        assert!((0..FEW_WAITING).all(|_| !is_refused(&between)));
        assert!(is_refused(&between));
    }

    #[test]
    fn a_process_can_always_have_a_few_requests() {
        let between = between();
        let new = || request(OWN, RequestMode::NoCors);
        let others = MOST_RUNNING;
        between.running.store(others, Ordering::Relaxed);
        let first = new();
        let first_id = first.id;
        let (network, _answers) = asked(&between, first).unwrap();
        for _ in 1..FEW_RUNNING {
            assert!(between.fetch(new()).is_some());
        }
        assert!(between.fetch(new()).is_none());
        assert_eq!(
            between.running.load(Ordering::Relaxed),
            others + FEW_RUNNING
        );

        network.send(end(first_id)).unwrap();
        assert!(between.network.recv().is_ok());

        // Room that others make is found as well.
        assert!(between.fetch(new()).is_none());
        between.running.fetch_sub(others, Ordering::Relaxed);
        assert!(between.network.recv().is_ok());
    }

    #[test]
    fn a_process_without_a_site_has_no_request_of_its_own() {
        let data = LoadData::new_for_new_unrelated_webview(url("data:text/html,"));
        let between = between_for(&data);
        let nameless =
            || request(OTHER, RequestMode::CorsMode).origin(ImmutableOrigin::new_opaque());
        between.running.store(MOST_RUNNING, Ordering::Relaxed);
        assert!(between.fetch(nameless()).is_none());
        between.running.store(0, Ordering::Relaxed);
        assert!(between.fetch(nameless()).is_some());
    }

    #[test]
    fn only_a_server_can_redirect_a_page() {
        let between = between();
        between.given_loads.give(TEST_PIPELINE_ID, &load(OWN, OWN));
        assert!(between.follow().is_none());
        assert!(between.fetch(page_load(OWN)).is_some());
        assert!(between.follow().is_none());

        between.load_and_redirect(&load(OWN, OWN), 302, "https://a.example/moved");
        let Some(CoreResourceMsg::FetchRedirect(request, answer, _)) = between.follow() else {
            panic!("expected the redirect");
        };
        assert_eq!(answer.headers[LOCATION], "https://a.example/moved");
        // The network code goes on from there.
        assert_eq!(request.build().current_url(), url(OWN));
        assert_eq!(
            between.redirected_load().url,
            url("https://a.example/moved")
        );
        assert!(between.follow().is_none());

        between.load_and_redirect(&load(OWN, OWN), 302, OTHER);
        assert!(between.follow().is_none());
        assert_eq!(between.redirected_load().url, url(OTHER));
        between.load_and_redirect(&load(OWN, OWN), 302, "file:///etc/passwd");
        assert!(between.follow().is_none());
        assert!(between.constellation.try_recv().is_err());
    }

    #[test]
    fn each_redirect_goes_on_from_the_one_before() {
        let between = between();
        let mut form = load(OWN, OWN);
        form.method = Method::POST;
        form.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        between.load_and_redirect(&form, 303, "https://a.example/done");
        let Some(CoreResourceMsg::FetchRedirect(request, _, page)) = between.follow() else {
            panic!("expected the redirect");
        };
        assert_eq!(request.method, Method::POST);
        assert_eq!(between.redirected_load().method, Method::GET);

        answer_with_redirect(
            &page,
            request.id,
            "https://a.example/done",
            307,
            "https://a.example/on",
        );
        let Some(CoreResourceMsg::FetchRedirect(request, _, page)) = between.follow() else {
            panic!("expected the redirect");
        };
        assert_eq!(request.method, Method::GET);
        assert!(!request.headers.contains_key(CONTENT_TYPE));
        between.redirected_load();

        answer_with_redirect(&page, request.id, "https://a.example/on", 307, OTHER);
        assert!(between.follow().is_none());
        let away = between.redirected_load();
        assert_eq!(away.method, Method::GET);
        assert!(away.headers.is_empty());
    }

    #[test]
    fn only_the_first_server_speaks_for_the_page() {
        let between = between();
        between.load_and_redirect(&load(OWN, OWN), 302, OTHER);
        between.follow();
        assert_eq!(*started_by(&between.redirected_load()), origin(OWN));

        between.load_and_redirect(&load(OTHER, OWN), 302, "https://c.example");
        between.follow();
        assert!(!started_by(&between.redirected_load()).is_tuple());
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

    /// Turns IndexedDB and the cookie store on or off. Other tests that need one of the two wait
    /// until the result is dropped.
    fn turn_on(is_on: bool) -> MutexGuard<'static, ()> {
        static IN_USE: Mutex<()> = Mutex::new(());
        let in_use = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        prefs::set(Preferences {
            dom_cookiestore_enabled: is_on,
            dom_indexeddb_enabled: is_on,
            ..Preferences::default()
        });
        in_use
    }

    /// Sends a message that no page may send. When its answer is gone, the checkpoint has also
    /// looked at what was sent to the same channel before.
    fn wait_until_refused(send: impl FnOnce(GenericSender<()>)) {
        let (sender, answer) = generic_channel::channel().unwrap();
        send(sender);
        assert!(answer.recv().is_err());
    }

    #[test]
    fn what_is_turned_off_is_refused() {
        let _turned_off = turn_on(false);
        let between = between();
        let id = CookieStoreId {
            namespace_id: OWN_NAMESPACE,
            index: Index::new(1).unwrap(),
        };
        let page = GenericCallback::new(|_| {}).unwrap();
        let listen = CoreResourceMsg::NewCookieListener(id, page, url(OWN));
        assert!(between.network(listen).is_none());

        let storage = between.page.storage.client_storage_handle();
        let _persisted = storage.persisted(origin(OWN), GenericCallback::new(|_| {}).unwrap());
        let _estimate = storage.estimate(origin(OWN), GenericCallback::new(|_| {}).unwrap());
        for area in [
            StorageIdentifier::Caches,
            StorageIdentifier::IndexedDB,
            StorageIdentifier::LocalStorage,
        ] {
            let tab = Some(TEST_WEBVIEW_ID);
            let area =
                storage.obtain_a_storage_bottle_map(StorageType::Local, tab, area, origin(OWN));
            assert!(area.try_recv_timeout(Duration::from_secs(10)).is_err());
        }
        assert!(between.client_storage.try_recv().is_err());

        let keys = CacheStorageThreadMessage::Keys {
            cache_name: "name".to_owned(),
            callback: GenericCallback::new(|_| {}).unwrap(),
            origin: origin(OWN),
        };
        GenericSend::send(&between.page.storage, keys).unwrap();
        wait_until_refused(|sender| {
            let exit = CacheStorageThreadMessage::Exit(sender);
            GenericSend::send(&between.page.storage, exit).unwrap();
        });
        assert!(between.cache_storage.try_recv().is_err());

        let page = ProfiledCallback::new(|_| {}).unwrap();
        let list = SyncOperation::GetDatabases(page, origin(OWN));
        GenericSend::send(&between.page.storage, IndexedDBThreadMsg::Sync(list)).unwrap();
        wait_until_refused(|sender| {
            let exit = IndexedDBThreadMsg::Sync(SyncOperation::Exit(sender));
            GenericSend::send(&between.page.storage, exit).unwrap();
        });
        assert!(between.indexed_db.try_recv().is_err());
    }

    #[test]
    fn a_process_only_uses_storage_areas_that_it_was_given() {
        let _turned_on = turn_on(true);
        let between = between();
        let (own_handle, own_messages) = generic_channel::channel().unwrap();
        let delete = |bottle_id| {
            let area = StorageProxyMap {
                bottle_id,
                handle: own_handle.clone().into(),
            };
            let answer = ProfiledCallback::new(|_| {}).unwrap();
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
            StorageIdentifier::IndexedDB,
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

    #[test]
    fn refused_messages_to_the_window_are_answered() {
        let between = between();
        let (sender, answer) = GenericCallback::new_blocking().unwrap();
        let read = EmbedderMsg::GetClipboardText(TEST_WEBVIEW_ID, sender);
        between.page.embedder.send(read).unwrap();
        let GateMessage::Embedder(event_loop, message, later) =
            between.constellation.recv().unwrap()
        else {
            panic!("expected the message");
        };
        assert_eq!(event_loop, TEST_SCRIPT_EVENT_LOOP_ID);
        let send_answer: SendAnswer = Box::new(|| embedder_messages::refuse(message));
        later.send(send_answer).unwrap();
        assert!(answer.recv().unwrap().is_err());
    }

    #[test]
    fn a_process_waits_for_the_constellation() {
        let between = between();
        let script = between.page.script.clone();
        for _ in 0..3 * MOST_AHEAD {
            let message = ScriptToConstellationMessage::ActivateDocument;
            script
                .send((TEST_WEBVIEW_ID, TEST_PIPELINE_ID, message))
                .unwrap();
        }
        let (mut read, mut waits) = (0, 0);
        while read < 3 * MOST_AHEAD {
            match between.constellation.recv().unwrap() {
                GateMessage::Done(done) => {
                    assert_eq!(read % MOST_AHEAD, 0);
                    thread::sleep(Duration::from_millis(100));
                    assert!(between.constellation.is_empty());
                    drop(done);
                    waits += 1;
                }
                _ => read += 1,
            }
        }
        assert_eq!(waits, 2);
    }

    #[test]
    fn a_message_cannot_list_too_much() {
        let between = between();
        let mut frames = (1..).map(|index| BrowsingContextId {
            namespace_id: OWN_NAMESPACE,
            index: Index::new(index).unwrap(),
        });
        let size = |browsing_context_id| IFrameSizeMsg {
            browsing_context_id,
            size: Default::default(),
            type_: WindowSizeType::Resize,
        };
        let is_passed_on = |message| {
            for message in [message, ScriptToConstellationMessage::ActivateDocument] {
                let message = (TEST_WEBVIEW_ID, TEST_PIPELINE_ID, message);
                between.page.script.send(message).unwrap();
            }
            let mut is_passed_on = false;
            while !matches!(
                between.constellation.recv().unwrap(),
                GateMessage::Script(_, _, ScriptToConstellationMessage::ActivateDocument, _)
            ) {
                is_passed_on = true;
            }
            is_passed_on
        };
        let sizes: Vec<_> = frames.by_ref().take(MOST_LISTED + 1).map(size).collect();
        let twice = vec![sizes[0], sizes[0]];
        let sizes_of = ScriptToConstellationMessage::IFrameSizes;
        assert!(is_passed_on(sizes_of(sizes[1..].to_vec())));
        assert!(!is_passed_on(sizes_of(sizes)));
        assert!(!is_passed_on(sizes_of(twice)));

        let router = MessagePortRouterId {
            namespace_id: OWN_NAMESPACE,
            index: Index::new(1).unwrap(),
        };
        let port = MessagePortId {
            namespace_id: OWN_NAMESPACE,
            index: Index::new(1).unwrap(),
        };
        for (count, may_pass) in [(MOST_LISTED, true), (MOST_LISTED + 1, false)] {
            let ports = vec![port; count];
            for message in [
                ScriptToConstellationMessage::CompleteMessagePortTransfer(router, ports.clone()),
                ScriptToConstellationMessage::MessagePortTransferResult(
                    None,
                    ports,
                    Default::default(),
                ),
            ] {
                assert_eq!(is_passed_on(message), may_pass);
            }
        }
    }

    #[test]
    fn the_last_broadcasts_of_a_process_are_still_sent() {
        let between = between();
        let message = ScriptToConstellationMessage::ActivateDocument;
        between
            .page
            .script
            .send((TEST_WEBVIEW_ID, TEST_PIPELINE_ID, message))
            .unwrap();
        let GateMessage::Script(.., copies) = between.constellation.recv().unwrap() else {
            panic!("expected the message");
        };
        let (sender, sent) = unbounded();
        for number in 0..500 {
            let sender = sender.clone();
            let send: SendAnswer = Box::new(move || {
                thread::sleep(Duration::from_millis(2));
                sender.send(number).unwrap();
            });
            copies.send(send).unwrap();
        }
        // They don't hold up anything else, or it would pile up.
        let message = ScriptToConstellationMessage::ActivateDocument;
        let script = &between.page.script;
        script
            .send((TEST_WEBVIEW_ID, TEST_PIPELINE_ID, message))
            .unwrap();
        between.constellation.recv().unwrap();
        assert!(sent.len() < 250);
        drop((between, copies, sender));
        assert!(sent.iter().eq(0..500));
    }

    #[test]
    fn a_process_draws_its_own_canvases() {
        let between = between();
        let (sender, _answer) = generic_channel::channel().unwrap();
        let message =
            ScriptToConstellationMessage::CreateCanvasPaintThread(Default::default(), sender);
        between
            .page
            .script
            .send((TEST_WEBVIEW_ID, TEST_PIPELINE_ID, message))
            .unwrap();
        assert!(matches!(
            between.canvases.recv().unwrap(),
            ScriptToConstellationMessage::CreateCanvasPaintThread(..)
        ));
        assert!(between.constellation.try_recv().is_err());
    }

    #[test]
    fn the_network_loads_the_address_that_was_checked() {
        let between = between();
        let addresses = |addresses: &[&str]| -> Vec<_> {
            addresses
                .iter()
                .map(|address| UrlWithBlobClaim::from_url_without_having_claimed_blob(url(address)))
                .collect()
        };
        between.given_loads.give(TEST_PIPELINE_ID, &load(OWN, OWN));
        for request in [page_load(OWN), request(OWN, RequestMode::CorsMode)] {
            let two_minds = request.url_list(addresses(&[OWN, "file:///etc/passwd"]));
            let passed = between.fetch(two_minds).unwrap();
            assert_eq!(passed.build().current_url(), url(OWN));
        }
        // Only for the rest of a video or sound, the page can say what led there.
        let other = "https://other.example/";
        for (first, count) in [(other, 1), ("file:///etc/passwd", 0)] {
            let rest = request(OWN, RequestMode::NoCors)
                .destination(Destination::Video)
                .url_list(addresses(&[first, "file:///etc/passwd"]));
            let passed = between.fetch(rest).unwrap().build();
            assert_eq!(passed.current_url(), url(OWN));
            assert_eq!(passed.redirect_count, count);
        }
    }

    #[test]
    fn an_earlier_address_loses_its_token() {
        let between = between();
        let (files, questions) = generic_channel::channel().unwrap();
        let answer = std::thread::spawn(move || {
            let Ok(CoreResourceMsg::ToFileManager(FileManagerThreadMsg::GetTokenForFile(
                _,
                sender,
            ))) = questions.recv()
            else {
                panic!("expected the question");
            };
            let (unused, _) = generic_channel::channel().unwrap();
            let reply = GetTokenForFileReply {
                token: Some(Uuid::new_v4()),
                revoke_sender: unused.clone(),
                refresh_sender: unused,
            };
            sender.send(reply).unwrap();
        });
        let resolver = BlobResolver {
            origin: url(OWN).origin(),
            resource_threads: &ResourceThreads::new(files),
        };
        let file = url(&format!("blob:{OWN}/{}", Uuid::new_v4()));
        let token = resolver.acquire_blob_token_for(&file);
        answer.join().unwrap();
        assert!(token.is_some());

        let without_token = UrlWithBlobClaim::from_url_without_having_claimed_blob(url(OWN));
        let rest = request(OWN, RequestMode::NoCors)
            .destination(Destination::Video)
            .url_list(vec![UrlWithBlobClaim::new(url(OWN), token), without_token]);
        let passed = between.fetch(rest).unwrap();
        assert_eq!(passed.url_list.len(), 2);
        assert!(
            passed
                .url_list
                .iter()
                .all(|address| address.token().is_none())
        );
    }

    #[test]
    fn a_page_load_has_a_limited_number_of_redirects() {
        let between = between();
        between.load_and_redirect(&load(OWN, OWN), 302, OWN);
        let mut hops = 1;
        while let Some(CoreResourceMsg::FetchRedirect(request, _, page)) = between.follow() {
            // The list of the page itself isn't used.
            assert_eq!(request.url_list.len(), hops);
            assert!(request.url_list.iter().all(|hop| hop.url() == url(OWN)));
            hops += 1;
            assert!(hops < 100, "there's no limit");
            answer_with_redirect(&page, request.id, OWN, 302, OWN);
        }
        // With the one that is refused. The network code allows 20 redirects.
        assert_eq!(hops, 21);
    }

    #[test]
    fn a_redirect_to_an_address_with_a_password_fails() {
        let between = between();
        between.load_and_redirect(&load(OWN, OWN), 302, "https://user:word@a.example/");
        assert!(between.follow().is_none());
    }

    #[test]
    fn requests_name_one_origin() {
        let between = between();
        let with_client = |origin| {
            let mut client = page_load(OWN).client.unwrap();
            client.origin = origin;
            request(OWN, RequestMode::NoCors).client(client)
        };
        let own = Origin::Origin(origin(OWN));
        assert!(between.fetch(with_client(own.clone())).is_some());
        for other in [origin("https://www.a.example"), origin(OTHER)] {
            assert!(between.fetch(with_client(Origin::Origin(other))).is_none());
        }
        assert!(between.fetch(with_client(Origin::Client)).is_none());
        let mut from_client = with_client(own);
        from_client.origin = Origin::Client;
        assert!(between.fetch(from_client).is_some());
    }

    /// A second address would get the cookies of the first one.
    #[test]
    fn web_sockets_have_one_address() {
        let between = between();
        for (address, original) in [
            ("wss://b.example/chat?a", "wss://a.example/chat"),
            ("wss://b.example/chat?b", "ws://b.example/chat?b"),
            ("ws://b.example:81/chat", "ws://b.example:81/chat"),
        ] {
            let mode = RequestMode::WebSocket {
                protocols: vec![],
                original_url: url(original),
            };
            let (_, action_receiver) = generic_channel::lazy_callback();
            let channels = FetchChannels::WebSocket {
                event_sender: ProfiledCallback::new(|_| {}).unwrap(),
                action_receiver,
            };
            let message = CoreResourceMsg::Fetch(request(address, mode), channels);
            let Some(CoreResourceMsg::Fetch(passed, _)) = between.network(message) else {
                panic!("expected the request");
            };
            assert_eq!(passed.url.url(), url(address));
            let RequestMode::WebSocket { original_url, .. } = passed.mode else {
                panic!("expected a web socket");
            };
            assert_eq!(original_url, url(address));
        }
    }

    #[test]
    fn a_process_has_a_limited_number_of_web_sockets() {
        let between = between();
        let open = || {
            let mode = RequestMode::WebSocket {
                protocols: vec![],
                original_url: url("wss://b.example/chat"),
            };
            let (sender, events) = unbounded();
            let event_sender = ProfiledCallback::new(move |event| {
                let _ = sender.send(event);
            });
            let (_, action_receiver) = generic_channel::lazy_callback();
            let channels = FetchChannels::WebSocket {
                event_sender: event_sender.unwrap(),
                action_receiver,
            };
            let request = request("wss://b.example/chat", mode);
            let passed = between.network(CoreResourceMsg::Fetch(request, channels));
            (passed, events)
        };
        let is_refused = || {
            let (passed, events) = open();
            passed.is_none() && matches!(events.recv(), Ok(Ok(WebSocketNetworkEvent::Fail)))
        };
        let mut open_sockets: Vec<_> = (0..MOST_SOCKETS).map(|_| open().0.unwrap()).collect();
        assert!(is_refused());
        open_sockets.pop();
        open_sockets.push(open().0.unwrap());
        assert!(is_refused());

        // They count for all processes, but each one can have a few.
        assert_eq!(between.running.load(Ordering::Relaxed), MOST_SOCKETS);
        between.running.fetch_add(MOST_RUNNING, Ordering::Relaxed);
        open_sockets.truncate(FEW_RUNNING - 1);
        open_sockets.push(open().0.unwrap());
        assert!(is_refused());
        open_sockets.pop();
        between.running.store(MOST_WITH_FEW, Ordering::Relaxed);
        assert!(is_refused());
    }

    /// The page would wait forever for a WebSocket that nobody opens.
    #[test]
    fn a_page_hears_of_a_web_socket_that_is_refused() {
        let between = between();
        let address = format!("wss://{}example/", "long.".repeat(60));
        let mode = RequestMode::WebSocket {
            protocols: vec![],
            original_url: url(&address),
        };
        let (sender, events) = unbounded();
        let event_sender = ProfiledCallback::new(move |event| {
            let _ = sender.send(event);
        });
        let channels = FetchChannels::WebSocket {
            event_sender: event_sender.unwrap(),
            action_receiver: generic_channel::lazy_callback().1,
        };
        let message = CoreResourceMsg::Fetch(request(&address, mode), channels);
        assert!(between.network(message).is_none());
        assert!(matches!(events.recv(), Ok(Ok(WebSocketNetworkEvent::Fail))));
    }

    #[test]
    fn a_panic_only_ends_what_caused_it() {
        assert!(go_on(|| panic!("no files left")).is_err());
        assert!(go_on(|| Ok(())).is_ok());
    }

    /// Only service workers use these, and the network code keeps a channel for each.
    #[test]
    fn network_mediators_are_refused_without_service_workers() {
        let between = between();
        for port in 1..=1000 {
            let (sender, _receiver) = generic_channel::channel().unwrap();
            let origin = origin(&format!("https://a.example:{port}"));
            let message = CoreResourceMsg::NetworkMediator(sender, origin);
            assert!(between.network(message).is_none());
        }
    }

    #[test]
    fn requests_only_name_pages_and_tabs_of_the_process() {
        PipelineNamespace::install(PipelineNamespaceId(79));
        let between = between();
        let other_page = PipelineId {
            namespace_id: PipelineNamespaceId(78),
            index: Index::new(1).unwrap(),
        };
        let mut request = request(OWN, RequestMode::CorsMode).pipeline_id(Some(TEST_PIPELINE_ID));
        request.target_webview_id = Some(TEST_WEBVIEW_ID);
        request.keep_alive = true;
        let passed = between.fetch(request.clone()).unwrap();
        assert_eq!(passed.target_webview_id, Some(TEST_WEBVIEW_ID));
        assert_eq!(passed.pipeline_id, Some(TEST_PIPELINE_ID));
        assert!(passed.keep_alive);

        let mut other = request.pipeline_id(Some(other_page));
        other.id = RequestId::default();
        other.target_webview_id = Some(WebViewId::new(PainterId::next()));
        let passed = between.fetch(other).unwrap();
        assert_eq!(passed.target_webview_id, None);
        assert_eq!(passed.pipeline_id, None);
        assert!(!passed.keep_alive);

        let (sender, answer) = generic_channel::channel().unwrap();
        let question = CoreResourceMsg::TotalSizeOfInFlightKeepAliveRecords(other_page, sender);
        assert!(between.network(question).is_none());
        assert_eq!(answer.recv().unwrap(), 0);
    }

    #[test]
    fn requests_dont_share_preloaded_answers() {
        let between = between();
        let mut preload = request(OTHER, RequestMode::CorsMode).preload_id(PreloadId::default());
        let mut client = RequestClient {
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin(OWN)),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Default::default(),
        };
        client
            .preloaded_resources
            .insert(PreloadKey::new(&preload), PreloadId::default());
        preload = preload.client(client);
        let passed = between.fetch(preload).unwrap();
        assert!(passed.preload_id.is_none());
        assert!(passed.client.unwrap().preloaded_resources.is_empty());
    }

    /// The part of the web cache that a request gets. The page always claims that of [`OTHER`].
    fn partition(between: &Between, mut request: RequestBuilder) -> NetworkSite {
        let claimed = NetworkSite::from_origin(&origin(OTHER));
        let mut client = page_load(OWN).client.unwrap();
        client.origin = request.origin.clone();
        client.network_partition_key = Some(claimed.clone());
        request = request.client(client);
        let passed = between.fetch(request).unwrap();
        let partition = passed.client.unwrap().network_partition_key.unwrap();
        assert_ne!(partition, claimed);
        partition
    }

    fn site_partition(address: &str) -> NetworkSite {
        NetworkSite::Tuple {
            scheme: String::new(),
            host: url(address).host().unwrap().to_owned(),
        }
    }

    #[test]
    fn requests_use_the_web_cache_of_the_main_page() {
        let between = between();
        let ask = |page, tab| {
            let mut request = request(OTHER, RequestMode::CorsMode).pipeline_id(page);
            request.target_webview_id = tab;
            partition(&between, request)
        };
        let (own, tab) = (site_partition(OWN), Some(TEST_WEBVIEW_ID));
        assert_eq!(ask(Some(TEST_PIPELINE_ID), None), own);
        // Fonts only name the tab.
        assert_eq!(ask(None, tab), own);
        // The process has just made this frame, and the constellation hasn't heard of it.
        let new_frame = PipelineId {
            namespace_id: OWN_NAMESPACE,
            index: Index::new(1).unwrap(),
        };
        between
            .pages
            .add_namespace(OWN_NAMESPACE, TEST_SCRIPT_EVENT_LOOP_ID);
        assert_eq!(ask(Some(new_frame), tab), own);
        let nobody = ask(None, None);
        assert!(matches!(nobody, NetworkSite::Opaque(_)));
        assert_eq!(ask(None, None), nobody);

        // A frame in a page of another site, in the same tab.
        let other_process = ScriptEventLoopId::new();
        let site = Site::for_origin(&origin(OTHER));
        let _paint = between.pages.start(other_process, &site, |_| ()).unwrap();
        let page = |number| PipelineId {
            namespace_id: PipelineNamespaceId(1),
            index: Index::new(number).unwrap(),
        };
        let (main_page, frame) = (page(1), page(2));
        between
            .pages
            .page_opened(main_page, other_process, TEST_WEBVIEW_ID, None);
        between.pages.page_opened(
            frame,
            TEST_SCRIPT_EVENT_LOOP_ID,
            TEST_WEBVIEW_ID,
            Some(main_page),
        );
        assert_eq!(ask(Some(frame), tab), site_partition(OTHER));
        assert_eq!(ask(Some(TEST_PIPELINE_ID), tab), own);
        // Now the tab alone doesn't tell which page it is, and other pages can't be named.
        assert_eq!(ask(None, tab), nobody);
        assert_eq!(ask(Some(main_page), None), nobody);

        // A frame of its own site, but in a frame of another one.
        let (foreign, inner) = (page(3), page(4));
        let main_page = Some(TEST_PIPELINE_ID);
        (between.pages).page_opened(foreign, other_process, TEST_WEBVIEW_ID, main_page);
        let process = TEST_SCRIPT_EVENT_LOOP_ID;
        (between.pages).page_opened(inner, process, TEST_WEBVIEW_ID, Some(foreign));
        let NetworkSite::Tuple { scheme, host } = ask(Some(inner), tab) else {
            panic!("it's in a page that has a site");
        };
        assert_eq!(scheme, APART);
        assert_eq!(Some(host), url(OWN).host().map(|host| host.to_owned()));
        assert_eq!(ask(main_page, tab), own);

        // Icons are asked for without a client.
        let icon = request(OTHER, RequestMode::NoCors).pipeline_id(Some(TEST_PIPELINE_ID));
        let client = between.fetch(icon).unwrap().client.unwrap();
        assert_eq!(client.network_partition_key, Some(own));
        assert_eq!(client.origin, Origin::Origin(origin(OWN)));
    }

    #[test]
    fn page_loads_use_the_web_cache_of_the_main_page() {
        let between = between();
        let load_data = LoadData::new_for_new_unrelated_webview(url("http://a.example/page"));
        between.load_and_redirect(&load_data, 302, OWN);
        let Some(CoreResourceMsg::FetchRedirect(request, ..)) = between.follow() else {
            panic!("expected the redirect");
        };
        let partition = request.client.unwrap().network_partition_key;
        assert_eq!(partition, Some(site_partition(OWN)));
    }

    #[test]
    fn a_page_from_a_file_reads_no_other_file() {
        let file = LoadData::new_for_new_unrelated_webview(url("file:///folder/page"));
        let between = between_for(&file);
        let ask = |address| {
            let request = request(address, RequestMode::NoCors);
            between.fetch(request.origin(ImmutableOrigin::new_opaque_for_file()))
        };
        assert!(ask("file:///folder/page?again").is_some());
        assert!(ask("file:///folder/other").is_none());
        assert!(ask("file:///folder/").is_none());
        assert!(ask(OTHER).is_some());
    }

    /// The origin comes with a message, and the page that gets it can be hacked.
    #[test]
    fn an_origin_without_a_name_opens_no_blob_of_another_process() {
        let between = between();
        let ask = |origin| {
            let (answer, _) = generic_channel::channel().unwrap();
            let end = FileManagerThreadMsg::RevokeBlobURL(Uuid::new_v4(), origin, answer);
            between.network(CoreResourceMsg::ToFileManager(end))
        };
        assert!(ask(ImmutableOrigin::new_opaque()).is_some());

        // Others hear of these.
        let other = ScriptEventLoopId::new();
        let [posts, loads] = [(); 2].map(|()| ImmutableOrigin::new_opaque());
        let mut load_data = LoadData::new_for_new_unrelated_webview(url(OTHER));
        load_data.load_origin = LoadOrigin::Script(MutableOrigin::new(loads.clone()).snapshot());
        let post = ScriptToConstellationMessage::PostMessage {
            target: TEST_BROWSING_CONTEXT_ID,
            source: TEST_PIPELINE_ID,
            target_origin: None,
            source_origin: posts.clone(),
            data: Default::default(),
        };
        let load = ScriptToConstellationMessage::LoadUrl(
            load_data,
            NavigationHistoryBehavior::Push,
            TargetSnapshotParams::default(),
        );
        for (message, origin) in [(post, &posts), (load, &loads)] {
            let message = (TEST_WEBVIEW_ID, TEST_PIPELINE_ID, message);
            between.page.script.send(message).unwrap();
            assert!(between.constellation.recv().is_ok());
            assert!(!between.claims.hold_origin(other, origin));
        }

        let heard_of = ImmutableOrigin::new_opaque();
        between.claims.hold_origin(other, &heard_of);
        assert!(ask(heard_of.clone()).is_none());
        let request = request(OTHER, RequestMode::NoCors).origin(heard_of.clone());
        assert!(between.fetch(request).is_none());

        PipelineNamespace::install(PipelineNamespaceId(81));
        let listen = ScriptToConstellationMessage::NewBroadcastChannelRouter(
            BroadcastChannelRouterId::new(),
            GenericCallback::new(|_| {}).unwrap(),
            heard_of,
        );
        let message = (TEST_WEBVIEW_ID, TEST_PIPELINE_ID, listen);
        between.page.script.send(message).unwrap();

        let Between {
            page,
            network,
            claims,
            constellation,
            ..
        } = between;
        drop(page);
        assert!(constellation.recv().is_err());
        // Until everything of the process has ended.
        while network.recv().is_ok() {}
        assert!(claims.hold_origin(other, &posts) && claims.hold_origin(other, &loads));
    }

    /// With a token, the file would outlast its process, and then nobody holds the origin.
    #[test]
    fn a_file_without_a_named_origin_has_no_token_for_other_processes() {
        let between = between();
        let (id, nameless) = (Uuid::new_v4(), ImmutableOrigin::new_opaque());
        let make = |origin: &ImmutableOrigin| {
            let make = FileManagerThreadMsg::PromoteMemory(id, blob("", 5), true, origin.clone());
            let passed = between.network(CoreResourceMsg::ToFileManager(make));
            passed.is_some()
        };
        let ask = || {
            let (sender, answer) = generic_channel::channel().unwrap();
            let ask = FileManagerThreadMsg::GetTokenForFile(id, sender);
            let passed = between.network(CoreResourceMsg::ToFileManager(ask));
            (passed.is_some(), answer)
        };
        let owner = ScriptEventLoopId::new();
        assert!(between.claims.hold_file(owner, id, &nameless));
        for _ in 0..2 {
            let (passed, answer) = ask();
            assert!(!passed && answer.recv().unwrap().token.is_none());
            assert!(!make(&origin(OWN)));
        }

        // Nor for one that the process has no token for yet.
        let (new_token_sender, answer) = generic_channel::channel().unwrap();
        let refresh = CoreResourceMsg::RefreshTokenForFile(BlobTokenRefreshRequest {
            blob_id: id,
            new_token_sender,
        });
        let (sender, reply) = generic_channel::channel().unwrap();
        let known = FileManagerThreadMsg::GetTokenForFile(Uuid::new_v4(), sender);
        let core_thread = &between.page.resources.core_thread;
        core_thread
            .send(CoreResourceMsg::ToFileManager(known))
            .unwrap();
        let Ok(CoreResourceMsg::ToFileManager(FileManagerThreadMsg::GetTokenForFile(_, sender))) =
            between.network.recv()
        else {
            panic!("expected the question for a token");
        };
        drop(sender);
        let tokens = reply.recv().unwrap().refresh_sender;
        tokens.send(refresh).unwrap();
        assert!(answer.recv().is_ok());
        assert!(between.network.try_recv().is_err());

        between.claims.forget_origins(owner);
        assert!(make(&nameless));
    }

    #[test]
    fn a_process_can_not_take_the_file_of_another_one() {
        let between = between();
        let (id, owner) = (Uuid::new_v4(), ScriptEventLoopId::new());
        assert!(between.claims.hold_file(owner, id, &origin(OTHER)));
        let nameless = ImmutableOrigin::new_opaque();
        let make = FileManagerThreadMsg::PromoteMemory(id, blob("", 5), true, nameless);
        assert!(
            between
                .network(CoreResourceMsg::ToFileManager(make))
                .is_none()
        );
        assert!(!between.claims.is_foreign_file(owner, id));
    }

    #[test]
    fn pages_without_a_site_have_a_web_cache_of_their_own() {
        let mut sandboxed = LoadData::new_for_new_unrelated_webview(url(OWN));
        sandboxed.creation_sandboxing_flag_set = SandboxingFlagSet::all();
        let file = LoadData::new_for_new_unrelated_webview(url("file:///page"));
        let mut seen = vec![];
        for load_data in [&sandboxed, &sandboxed, &file] {
            let between = between_for(load_data);
            let ask = |page| {
                let request = request(OTHER, RequestMode::CorsMode)
                    .origin(ImmutableOrigin::new_opaque())
                    .pipeline_id(page);
                partition(&between, request)
            };
            let own = ask(Some(TEST_PIPELINE_ID));
            assert!(matches!(own, NetworkSite::Opaque(_)));
            assert_eq!(ask(None), own);
            assert!(!seen.contains(&own));
            seen.push(own);
        }
    }

    #[test]
    fn an_origin_without_a_name_does_not_lead_into_the_web_cache_of_others() {
        let opaque = ImmutableOrigin::new_opaque();
        let ask = |between: &Between, mode| {
            let request = request(OWN, mode)
                .origin(opaque.clone())
                .pipeline_id(Some(TEST_PIPELINE_ID));
            partition(between, request)
        };
        let (first, second) = (between(), between());
        let own = ask(&first, RequestMode::CorsMode);
        assert!(matches!(own, NetworkSite::Opaque(_)));
        assert_eq!(ask(&first, RequestMode::NoCors), own);
        assert_ne!(ask(&second, RequestMode::CorsMode), own);
    }

    #[test]
    fn a_server_has_a_name_that_is_not_too_long() {
        let between = between();
        let name = |length: usize| format!("{}.example", "a".repeat(length - 8));
        for (address, passes) in [
            (format!("https://{}/", name(253)), true),
            (format!("https://{}./", name(253)), true),
            (format!("https://{}/", name(254)), false),
            (format!("wss://{}/", "a.".repeat(10_000)), false),
        ] {
            let request = request(&address, RequestMode::NoCors);
            assert_eq!(between.fetch(request).is_some(), passes, "{address}");
        }
    }

    #[test]
    fn cookies_are_only_for_web_addresses() {
        let between = between();
        let address = || url("other://b.example/");
        let (sender, answer) = generic_channel::channel().unwrap();
        let ask = CoreResourceMsg::GetCookieStringForUrl(address(), sender, CookieSource::NonHTTP);
        assert!(between.network(ask).is_none());
        assert_eq!(answer.recv().unwrap(), None);
        let set = CoreResourceMsg::SetCookiesForUrl(address(), vec![], CookieSource::NonHTTP);
        assert!(between.network(set).is_none());
    }

    #[test]
    fn answers_come_through_the_checkpoint() {
        let _turned_on = turn_on(true);
        let between = between();
        // The storage code can't deal with a page that has closed its end.
        let (sender, closed) = generic_channel::channel().unwrap();
        drop(closed);
        let question = WebStorageThreadMsg::Length(
            sender,
            WebStorageType::Local,
            TEST_WEBVIEW_ID,
            origin(OWN),
        );
        GenericSend::send(&between.page.storage, question).unwrap();
        let WebStorageThreadMsg::Length(answer, ..) = between.web_storage.recv().unwrap() else {
            panic!("expected the question");
        };
        assert!(answer.send(1).is_ok());

        // Only the thread of the process may wait for the page.
        let (sender, threads) = unbounded();
        let page = ProfiledCallback::new(move |_| {
            let _ = sender.send(thread::current().name().map(str::to_owned));
        })
        .unwrap();
        let question = IndexedDBThreadMsg::Sync(SyncOperation::GetDatabases(page, origin(OWN)));
        GenericSend::send(&between.page.storage, question).unwrap();
        let IndexedDBThreadMsg::Sync(SyncOperation::GetDatabases(answer, _)) =
            between.indexed_db.recv().unwrap()
        else {
            panic!("expected the question");
        };
        answer.send(Ok(vec![])).unwrap();
        let thread = threads.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(thread.as_deref(), Some("PageGate"));
    }

    #[test]
    fn requests_only_name_pages_of_the_site() {
        let between = between();
        let from = |address: &str| {
            let mut request = request(OTHER, RequestMode::CorsMode);
            request.referrer = Referrer::ReferrerUrl(url(address));
            between.fetch(request).unwrap().referrer
        };
        assert!(matches!(from(OWN), Referrer::ReferrerUrl(page) if page == url(OWN)));
        // An honest style sheet from another site does this.
        assert!(matches!(from(OTHER), Referrer::NoReferrer));
        assert!(matches!(from("other://b.example"), Referrer::NoReferrer));
    }

    #[test]
    fn only_some_kinds_of_addresses_are_for_websites() {
        let between = between();
        let give = |address| {
            let load_data = load(OWN, address);
            between.given_loads.give(TEST_PIPELINE_ID, &load_data);
        };
        for refused in [
            "chrome:allowcert",
            "about:memory",
            "resource://file",
            "other://a.example",
            "ws://a.example",
        ] {
            let load = request(refused, RequestMode::NoCors);
            assert!(between.fetch(load).is_none(), "{refused}");
            give(refused);
            assert!(between.fetch(page_load(refused)).is_none(), "{refused}");
        }
        for allowed in ["data:text/plain,hi", "about:blank", "http://a.example"] {
            let load = request(allowed, RequestMode::NoCors);
            assert!(between.fetch(load).is_some(), "{allowed}");
            // The browser doesn't ask the network for blank pages.
            give(allowed);
            let page = between.fetch(page_load(allowed));
            assert_eq!(page.is_some(), allowed != "about:blank", "{allowed}");
        }
    }

    #[test]
    fn pages_without_an_origin_have_no_storage() {
        let between = between();
        let (sender, answer) = generic_channel::channel().unwrap();
        let question = WebStorageThreadMsg::Length(
            sender,
            WebStorageType::Local,
            TEST_WEBVIEW_ID,
            ImmutableOrigin::new_opaque(),
        );
        GenericSend::send(&between.page.storage, question).unwrap();
        assert!(answer.recv().is_err());
        assert!(between.web_storage.try_recv().is_err());
    }

    #[test]
    fn a_process_copies_the_session_only_to_a_tab_that_it_opened() {
        let between = between();
        PipelineNamespace::install(OWN_NAMESPACE);
        let new = WebViewId::mock_for_testing(BrowsingContextId::new());
        let copy = |dest| {
            let (sender, answer) = generic_channel::channel().unwrap();
            let message = WebStorageThreadMsg::Clone {
                sender,
                src: TEST_WEBVIEW_ID,
                dest,
            };
            GenericSend::send(&between.page.storage, message).unwrap();
            answer
        };
        let is_refused =
            |dest| copy(dest).recv().is_err() && between.web_storage.try_recv().is_err();
        assert!(is_refused(new));
        let opened = |by| between.claims.tab_opened(by, TEST_WEBVIEW_ID, new);
        opened(TEST_SCRIPT_EVENT_LOOP_ID);
        // Not the tab that it opened, and then the time for it is over.
        assert!(is_refused(TEST_WEBVIEW_ID) && is_refused(new));
        opened(TEST_SCRIPT_EVENT_LOOP_ID);
        let answer = copy(new);
        let Ok(WebStorageThreadMsg::Clone { sender, .. }) = between.web_storage.recv() else {
            unreachable!()
        };
        sender.send(()).unwrap();
        assert!(answer.recv().is_ok());
        assert!(is_refused(new));
    }

    #[test]
    fn history_states_of_other_sites_are_refused() {
        let between = between();
        let state = |namespace_id| HistoryStateId {
            namespace_id,
            index: Index::new(1).unwrap(),
        };
        let (own, other) = (state(OWN_NAMESPACE), state(PipelineNamespaceId(78)));
        let set = |id| between.network(CoreResourceMsg::SetHistoryState(id, vec![1]));
        let get = |id| {
            let (sender, answer) = generic_channel::channel().unwrap();
            let passed = between.network(CoreResourceMsg::GetHistoryState(id, sender));
            (passed, answer)
        };
        assert!(set(other).is_none());
        assert_eq!(get(other).1.recv().unwrap(), None);
        assert!(set(own).is_some());
        let (Some(CoreResourceMsg::GetHistoryState(_, sender)), answer) = get(own) else {
            panic!("expected the question");
        };
        sender.send(Some(vec![1])).unwrap();
        assert_eq!(answer.recv().unwrap(), Some(vec![1]));

        let remove = CoreResourceMsg::RemoveHistoryStates(vec![other, own]);
        assert!(matches!(
            between.network(remove),
            Some(CoreResourceMsg::RemoveHistoryStates(ids)) if ids == [own]
        ));
    }

    #[test]
    fn prefetches_count_as_requests() {
        let between = between();
        let prefetch = |address| {
            let request = request(address, RequestMode::NoCors);
            let id = request.id;
            between
                .network(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch))
                .map(|message| match message {
                    CoreResourceMsg::Fetch(_, FetchChannels::ResponseMsg(network)) => (id, network),
                    _ => panic!("expected a request with an answer"),
                })
        };
        let (first, network) = prefetch(OWN).unwrap();
        assert!(prefetch("file:///etc/passwd").is_none());
        for _ in 1..MOST_RUNNING {
            assert!(prefetch(OTHER).is_some());
        }
        assert!(prefetch(OWN).is_none());

        let waits = request(OWN, RequestMode::NoCors);
        let waits_id = waits.id;
        assert!(between.fetch(waits).is_none());
        network.send(end(first)).unwrap();
        let CoreResourceMsg::Fetch(started, _) = between.network.recv().unwrap() else {
            panic!("expected the request that waited");
        };
        assert_eq!(started.id, waits_id);
    }

    #[test]
    fn a_page_load_ends_with_its_page() {
        let between = between();
        between.given_loads.give(TEST_PIPELINE_ID, &load(OWN, OWN));
        let page = page_load(OWN);
        let _running = asked(&between, page.clone()).unwrap();
        let exited = (
            TEST_WEBVIEW_ID,
            TEST_PIPELINE_ID,
            ScriptToConstellationMessage::PipelineExited,
        );
        between.page.script.send(exited).unwrap();
        loop {
            match between.network.recv().unwrap() {
                CoreResourceMsg::Cancel(ids) if ids == [page.id] => break,
                // From `asked`.
                CoreResourceMsg::Cancel(_) => {}
                _ => panic!("expected the end of the page load"),
            }
        }
        // The load can also come after the end of its page.
        assert!(asked(&between, page_load(OWN)).is_none());
    }

    #[test]
    fn a_page_load_that_waits_ends_with_its_page() {
        let between = between();
        let new = || request(OWN, RequestMode::NoCors);
        let first = new();
        let first_id = first.id;
        let (network, _answers) = asked(&between, first).unwrap();
        for _ in 1..MOST_RUNNING {
            assert!(between.fetch(new()).is_some());
        }
        between.given_loads.give(TEST_PIPELINE_ID, &load(OWN, OWN));
        assert!(asked(&between, page_load(OWN)).is_none());
        let waits = new();
        let waits_id = waits.id;
        assert!(between.fetch(waits).is_none());

        let exited = ScriptToConstellationMessage::PipelineExited;
        let exited = (TEST_WEBVIEW_ID, TEST_PIPELINE_ID, exited);
        between.page.script.send(exited).unwrap();
        // The checkpoint has handled it once it's here.
        while !matches!(
            between.constellation.recv().unwrap(),
            GateMessage::Script(_, _, ScriptToConstellationMessage::PipelineExited, _)
        ) {}
        network.send(end(first_id)).unwrap();
        let CoreResourceMsg::Fetch(started, _) = between.network.recv().unwrap() else {
            panic!("expected the request that waited");
        };
        assert_eq!(started.id, waits_id);
    }

    #[test]
    fn requests_end_with_their_process() {
        let between = between();
        let ends = between.fetch(request(OWN, RequestMode::NoCors)).unwrap();
        let mut stays = request(OWN, RequestMode::NoCors).pipeline_id(Some(TEST_PIPELINE_ID));
        stays.keep_alive = true;
        let stays = between.fetch(stays).unwrap().id;

        let Between { page, network, .. } = between;
        drop(page);
        // The channel closes after the last message. `Between::network` cancels something too.
        let mut cancelled = vec![];
        while let Ok(message) = network.recv() {
            if let CoreResourceMsg::Cancel(ids) = message {
                cancelled.extend(ids.into_iter().map(|id| (id, Instant::now())));
            }
        }
        let [.., (first, soon), (last, late)] = cancelled[..] else {
            panic!("expected the end of both");
        };
        assert_eq!((first, last), (ends.id, stays));
        assert!(late - soon > Duration::from_secs(5));
    }

    #[test]
    fn cookie_stores_belong_to_a_process() {
        let _turned_on = turn_on(true);
        let between = between();
        let store = |namespace_id| CookieStoreId {
            namespace_id,
            index: Index::new(1).unwrap(),
        };
        let (own, other) = (store(OWN_NAMESPACE), store(PipelineNamespaceId(78)));
        let listen = |id| {
            let page = GenericCallback::new(|_| {}).unwrap();
            between.network(CoreResourceMsg::NewCookieListener(id, page, url(OWN)))
        };
        let read = |id| {
            between.network(CoreResourceMsg::GetAllCookieDataForUrlAsync(
                id,
                url(OWN),
                None,
            ))
        };
        assert!(listen(other).is_none());
        assert!(read(other).is_none());
        assert!(
            between
                .network(CoreResourceMsg::RemoveCookieListener(other))
                .is_none()
        );
        assert!(listen(own).is_some());
        assert!(read(own).is_some());

        // The page can't take its listener away itself if its process was stopped.
        let Between { page, network, .. } = between;
        drop(page);
        loop {
            match network.recv().unwrap() {
                CoreResourceMsg::RemoveCookieListener(id) => break assert_eq!(id, own),
                CoreResourceMsg::Cancel(_) => {}
                _ => panic!("expected the end of the listener"),
            }
        }
    }

    #[test]
    fn tokens_for_files_end_with_the_process() {
        let between = between();
        let (file, token) = (Uuid::new_v4(), Uuid::new_v4());
        let end = |token| {
            CoreResourceMsg::RevokeTokenForFile(BlobTokenRevocationRequest {
                token,
                blob_id: file,
            })
        };
        assert!(between.network(end(token)).is_none());

        let (sender, answer) = generic_channel::channel().unwrap();
        let question = FileManagerThreadMsg::GetTokenForFile(file, sender);
        let Some(CoreResourceMsg::ToFileManager(FileManagerThreadMsg::GetTokenForFile(_, sender))) =
            between.network(CoreResourceMsg::ToFileManager(question))
        else {
            panic!("expected the question");
        };
        let (unused, _) = generic_channel::channel().unwrap();
        sender
            .send(GetTokenForFileReply {
                token: Some(token),
                revoke_sender: unused.clone(),
                refresh_sender: unused,
            })
            .unwrap();
        assert_eq!(answer.recv().unwrap().token, Some(token));

        let Between { page, network, .. } = between;
        drop(page);
        loop {
            match network.recv().unwrap() {
                CoreResourceMsg::RevokeTokenForFile(request) => {
                    break assert_eq!((request.blob_id, request.token), (file, token));
                }
                CoreResourceMsg::Cancel(_) => {}
                _ => panic!("expected the end of the token"),
            }
        }
    }

    fn file_manager() -> FileManager {
        // The network code reads files there.
        static RUNTIME: std::sync::Once = std::sync::Once::new();
        RUNTIME.call_once(|| std::mem::forget(net::async_runtime::init_async_runtime()));
        let embedder = GenericEmbedderProxy {
            sender: unbounded().0,
            event_loop_waker: Box::new(paint_messages::tests::NoWaker),
        };
        FileManager::new(embedder, BlobTokenCommunicator::stub_for_testing())
    }

    /// Whether the network code has a blob or file with a valid address under this id.
    fn has_address(files: &FileManager, id: Uuid) -> bool {
        let (sender, answer) = generic_channel::channel().unwrap();
        files.handle(FileManagerThreadMsg::GetTokenForFile(id, sender));
        let token = answer.recv().unwrap().token;
        if let Some(token) = token {
            files.handle(FileManagerThreadMsg::RevokeTokenForFile(token, id));
        }
        token.is_some()
    }

    fn blob(process: &str, size: usize) -> BlobBuf {
        BlobBuf {
            filename: Some(process.to_owned()),
            type_string: String::new(),
            size: size as u64,
            bytes: vec![0; size],
        }
    }

    /// The page makes a blob of 5 bytes with an address, and only the address holds it.
    fn make_blob(between: &Between, files: &FileManager) -> (Uuid, String) {
        let id = Uuid::new_v4();
        let blob = blob("", 5);
        let promote = FileManagerThreadMsg::PromoteMemory(id, blob, true, origin(OWN));
        let (answer, _) = generic_channel::channel().unwrap();
        let let_go = FileManagerThreadMsg::DecRef(id, origin(OWN), answer);
        let mut process = String::new();
        for message in [promote, let_go] {
            // The page gets an answer to the second one, so this doesn't wait for more.
            let core_thread = &between.page.resources.core_thread;
            core_thread
                .send(CoreResourceMsg::ToFileManager(message))
                .unwrap();
            let CoreResourceMsg::ToFileManager(message) = between.network.recv().unwrap() else {
                panic!("expected a message about files");
            };
            if let FileManagerThreadMsg::PromoteMemory(_, blob, ..) = &message {
                process = blob.filename.clone().unwrap();
            }
            files.handle(message);
        }
        (id, process)
    }

    /// Pages of one site can have different origins.
    #[test]
    fn a_blob_ends_with_its_process_whatever_its_neighbours_say() {
        let messages = [
            FileManagerThreadMsg::RevokeBlobURL,
            FileManagerThreadMsg::DecRef,
        ];
        for message in messages {
            let between = between();
            let id = Uuid::new_v4();
            let promote = FileManagerThreadMsg::PromoteMemory(id, blob("", 5), true, origin(OWN));
            between.network(CoreResourceMsg::ToFileManager(promote));
            let (answer, _) = generic_channel::channel().unwrap();
            let neighbour = origin("https://neighbour.a.example/");
            between.network(CoreResourceMsg::ToFileManager(message(
                id, neighbour, answer,
            )));
            let Between { page, network, .. } = between;
            drop(page);
            // Both of what holds the blob ends, in the name of its own origin.
            let mut ended = [false; 2];
            while let Ok(message) = network.recv() {
                let CoreResourceMsg::ToFileManager(message) = message else {
                    continue;
                };
                match message {
                    FileManagerThreadMsg::RevokeBlobURL(_, by, _) if by == origin(OWN) => {
                        ended[0] = true;
                    }
                    FileManagerThreadMsg::DecRef(_, by, _) if by == origin(OWN) => ended[1] = true,
                    _ => {}
                }
            }
            assert_eq!(ended, [true; 2]);
        }
    }

    #[test]
    fn blobs_end_with_their_process() {
        let between = between();
        let files = file_manager();
        let (id, process) = make_blob(&between, &files);
        let (other_id, _) = make_blob(&between, &files);
        assert!(has_address(&files, id) && has_address(&files, other_id));
        let can_read = |id| {
            let (sender, answer) = std::sync::mpsc::channel();
            let page = ProfiledCallback::new(move |part| {
                let _ = sender.send(matches!(part, Ok(Ok(_))));
            });
            let read = FileManagerThreadMsg::ReadFile(page.unwrap(), id, origin(OWN));
            files.handle(read);
            answer.recv_timeout(Duration::from_secs(10)).unwrap()
        };
        assert!(can_read(id));

        // Something still loads one of them.
        let (sender, token) = generic_channel::channel().unwrap();
        files.handle(FileManagerThreadMsg::GetTokenForFile(id, sender));
        let token = token.recv().unwrap().token.unwrap();

        let Between { page, network, .. } = between;
        drop(page);
        for _ in 0..2 {
            loop {
                match network.recv().unwrap() {
                    CoreResourceMsg::ToFileManager(message) => break files.handle(message),
                    CoreResourceMsg::Cancel(_) => {}
                    _ => panic!("expected the end of a blob"),
                }
            }
        }
        assert!(!has_address(&files, id) && !has_address(&files, other_id));
        // What is left is only for that load.
        assert!(!can_read(id));

        // There is room for as much as a process can have only after the load has ended.
        let all = |id| {
            let blob = blob(&process, 512 << 20);
            files.handle(FileManagerThreadMsg::PromoteMemory(
                id,
                blob,
                true,
                origin(OWN),
            ));
            has_address(&files, id)
        };
        assert!(!all(Uuid::new_v4()));
        files.handle(FileManagerThreadMsg::RevokeTokenForFile(token, id));
        assert!(all(Uuid::new_v4()));
    }

    #[test]
    fn blobs_have_a_limit() {
        let files = file_manager();
        let (answer, _) = generic_channel::channel().unwrap();
        let make = |process: &str, megabytes: usize| {
            let id = Uuid::new_v4();
            let blob = blob(process, megabytes << 20);
            files.handle(FileManagerThreadMsg::PromoteMemory(
                id,
                blob,
                true,
                origin(OWN),
            ));
            files.handle(FileManagerThreadMsg::DecRef(
                id,
                origin(OWN),
                answer.clone(),
            ));
            has_address(&files, id).then_some(id)
        };
        let end = |id| {
            files.handle(FileManagerThreadMsg::RevokeBlobURL(
                id,
                origin(OWN),
                answer.clone(),
            ));
        };
        let first = make("a", 300).unwrap();
        assert!(make("a", 300).is_none());
        // Others still have room, and the process has some again after an address has ended.
        make("b", 300).unwrap();
        end(first);
        make("a", 300).unwrap();

        // All of them together have a limit too.
        for process in ["c", "d", "e"] {
            make(process, 400).unwrap();
        }
        assert!(make("f", 400).is_none());
        make("f", 100).unwrap();
    }

    #[test]
    fn only_the_person_says_which_files() {
        let between = between();
        let request = |from| FilePickerRequest {
            origin: origin(from),
            current_paths: vec!["/etc/passwd".into()],
            filter_patterns: vec![],
            allow_select_multiple: false,
            accept_current_paths_for_testing: true,
            select_directory: false,
        };
        let control = EmbedderControlId {
            webview_id: TEST_WEBVIEW_ID,
            pipeline_id: TEST_PIPELINE_ID,
            index: Epoch(0),
        };
        let (sender, answered) = unbounded();
        let page = ProfiledCallback::new(move |answer| {
            let Ok(EmbedderControlResponse::FilePicker(files)) = answer else {
                panic!("this isn't an answer about files");
            };
            let _ = sender.send(files.map(|files| files.len()));
        })
        .unwrap();
        let answer = || answered.recv_timeout(Duration::from_secs(10)).unwrap();
        let ask = |request| {
            let ask = FileManagerThreadMsg::SelectFiles(control, request, page.clone());
            between.network(CoreResourceMsg::ToFileManager(ask))
        };
        let go_on = |is_allowed| {
            let message = between.constellation.recv_timeout(Duration::from_secs(10));
            let Ok(GateMessage::PickFiles(_, id, go_on)) = message else {
                panic!("the constellation isn't asked");
            };
            assert_eq!(id, control);
            go_on(is_allowed);
        };

        assert!(ask(request(OWN)).is_none());
        go_on(None);
        assert_eq!(answer(), None);

        // Another site would get the files.
        assert!(ask(request(OTHER)).is_none());
        assert!(between.constellation.try_recv().is_err());

        let asked = || {
            let message = between.network.try_recv_timeout(Duration::from_secs(10));
            let Ok(CoreResourceMsg::ToFileManager(FileManagerThreadMsg::SelectFiles(
                _,
                asked,
                page,
            ))) = message
            else {
                panic!("the network code isn't asked");
            };
            (asked, page)
        };
        // What the person has dropped on it isn't asked for again.
        let dropped = vec![std::path::PathBuf::from("/dropped")];
        assert!(ask(request(OWN)).is_none());
        go_on(Some(dropped.clone()));
        let (given, _) = asked();
        assert!(given.accept_current_paths_for_testing && given.current_paths == dropped);

        assert!(ask(request(OWN)).is_none());
        go_on(Some(Vec::new()));
        let (asked, page) = asked();
        assert!(asked.current_paths.is_empty() && !asked.accept_current_paths_for_testing);
        let file = SelectedFile {
            id: Uuid::new_v4(),
            filename: "picture.png".into(),
            modified: std::time::SystemTime::now(),
            size: 1,
            type_string: "image/png".to_owned(),
            relative_path: None,
        };
        let id = file.id;
        page.send(EmbedderControlResponse::FilePicker(Some(vec![file])))
            .unwrap();
        assert_eq!(answer(), Some(1));
        // The page can let go of it, as of a file that it made itself.
        assert!(
            !between
                .claims
                .is_foreign_file(TEST_SCRIPT_EVENT_LOOP_ID, id)
        );
        let (sender, _) = generic_channel::channel().unwrap();
        let drop = FileManagerThreadMsg::DecRef(id, origin(OWN), sender);
        assert!(
            between
                .network(CoreResourceMsg::ToFileManager(drop))
                .is_some()
        );
    }
}
