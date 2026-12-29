/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Takes the answers of the network to the requests of one page process, looks at them and queues
//! them for the page.
//!
//! All requests of a process share one channel, because each channel costs open files, and the
//! browser may only have a limited number of those.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;

use crossbeam_channel::{Sender, unbounded};
use ipc_channel::ipc;
use log::warn;
use net_traits::request::{RequestBuilder, RequestId, RequestMode};
use net_traits::{
    CoreResourceMsg, CoreResourceThread, FetchMetadata, FetchResponseMsg, NetworkError,
    ResourceFetchTiming, ResourceTimingType,
};
use servo_base::generic_channel::{GenericCallback, SendError};
use servo_base::id::PipelineId;

use crate::given_loads::GivenLoads;
use crate::private_answers::{AnswerFilter, KnownMedia};
use crate::site::Site;

type Page = GenericCallback<FetchResponseMsg>;

/// How many bytes may wait for a page process that doesn't take its answers. Honest pages stay
/// far below this at the speed of the internet, but servers on this computer can be much faster.
///
/// `ipc-channel` gives up the whole channel when 128 MB wait there. This is less, so that only the
/// answers which are too large end, and the page is told.
const MOST_WAITING: usize = 96 * 1024 * 1024;

/// What a message takes besides the body, roughly.
const MESSAGE_SIZE: usize = 1024;

/// A message on its way to the page.
pub(crate) struct Delivery {
    page: Page,
    message: FetchResponseMsg,
    waiting: Waiting,
}

impl Delivery {
    pub(crate) fn send(self) {
        let _ = self.page.send(self.message);
        *self.waiting.in_channel.lock().unwrap() = ipc::waiting_after_last_send();
    }
}

/// Counts bytes as waiting until it's dropped.
struct Waiting {
    size: usize,
    all: Arc<AtomicUsize>,
    in_channel: Arc<Mutex<ipc::Waiting>>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.all.fetch_sub(self.size, Ordering::Relaxed);
    }
}

/// The answer to one request.
struct Answer {
    page: Page,
    /// If this is a page load, which page it's for.
    page_load: Option<(GivenLoads, PipelineId)>,
    filter: AnswerFilter,
    queue: Queue,
    /// Whether the page knows yet if there is an answer.
    has_started: bool,
    is_stopped: bool,
    outlives_page: bool,
}

#[derive(Clone)]
struct Queue {
    to_page: Sender<Delivery>,
    /// What waits for the thread of the checkpoint, and then in the channel to the page.
    waiting: Arc<AtomicUsize>,
    in_channel: Arc<Mutex<ipc::Waiting>>,
    network: CoreResourceThread,
}

impl Queue {
    fn is_full(&self) -> bool {
        let in_channel = self.in_channel.lock().unwrap().bytes();
        self.waiting.load(Ordering::Relaxed) + in_channel >= MOST_WAITING
    }
}

impl Answer {
    /// This runs on a thread that all channels share, so it may never wait for the page.
    fn next(&mut self, message: FetchResponseMsg) {
        // This has to see what the network says itself, because redirects depend on it.
        if let Some((given_loads, id)) = &self.page_load {
            given_loads.answered(*id, &message);
        }
        if self.is_stopped {
            return;
        }
        let is_start = matches!(message, FetchResponseMsg::ProcessResponse(..));
        let id = message.request_id();
        let messages = self.filter.next(message);
        // Nobody gets the rest of a file that isn't opened, and it can be large.
        if is_start && self.page_load.is_some() && self.filter.is_blocked() {
            cancel(self.queue.network.clone(), id);
        }
        for message in messages {
            let is_body = matches!(message, FetchResponseMsg::ProcessResponseChunk(..));
            if is_body && self.queue.is_full() {
                return self.stop(message.request_id());
            }
            self.pass_on(message);
        }
    }

    fn pass_on(&mut self, message: FetchResponseMsg) {
        self.has_started |= matches!(message, FetchResponseMsg::ProcessResponse(..));
        let size = MESSAGE_SIZE
            + match &message {
                FetchResponseMsg::ProcessResponseChunk(_, chunk) => chunk.len(),
                FetchResponseMsg::ProcessResponse(_, Ok(metadata)) => size_of_headers(metadata),
                _ => 0,
            };
        self.queue.waiting.fetch_add(size, Ordering::Relaxed);
        let _ = self.queue.to_page.send(Delivery {
            page: self.page.clone(),
            message,
            waiting: Waiting {
                size,
                all: self.queue.waiting.clone(),
                in_channel: self.queue.in_channel.clone(),
            },
        });
    }

    /// Ends the answer with an error, because too much is waiting already.
    fn stop(&mut self, id: RequestId) {
        self.is_stopped = true;
        cancel(self.queue.network.clone(), id);
        // The only error that the page code doesn't take for a normal end when it comes this late.
        let error = NetworkError::DecompressionError;
        warn!("Stopped an answer, because the page doesn't take its answers");
        if !self.has_started {
            self.pass_on(FetchResponseMsg::ProcessResponse(id, Err(error.clone())));
        }
        self.pass_on(FetchResponseMsg::ProcessResponseEOF(
            id,
            Err(error),
            ResourceFetchTiming::new(ResourceTimingType::Error),
        ));
    }
}

fn size_of_headers(metadata: &FetchMetadata) -> usize {
    let headers = metadata.metadata().headers.as_ref();
    headers.map_or(0, |headers| {
        headers
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len())
            .sum()
    })
}

/// Tells the network code to stop, from a thread that may wait for it.
fn cancel(network: CoreResourceThread, id: RequestId) {
    static CANCELLED: LazyLock<Sender<(CoreResourceThread, RequestId)>> = LazyLock::new(|| {
        let (sender, cancelled) = unbounded::<(CoreResourceThread, RequestId)>();
        let _ = thread::Builder::new()
            .name("CancelAnswers".to_owned())
            .spawn(move || {
                for (network, id) in cancelled {
                    let _ = network.send(CoreResourceMsg::Cancel(vec![id]));
                }
            });
        sender
    });
    let _ = CANCELLED.send((network, id));
}

/// The answers that one page process is waiting for.
pub(crate) struct Answers {
    site: Site,
    given_loads: GivenLoads,
    queue: Queue,
    known_media: KnownMedia,
    running: Arc<Mutex<HashMap<RequestId, Answer>>>,
    shared_channel: Page,
}

impl Answers {
    pub(crate) fn new(
        site: Site,
        given_loads: GivenLoads,
        network: CoreResourceThread,
        to_page: Sender<Delivery>,
    ) -> Result<Self, SendError> {
        let running: Arc<Mutex<HashMap<RequestId, Answer>>> = Arc::default();
        let answers = running.clone();
        let shared_channel = GenericCallback::new(move |message| {
            let Ok(message): Result<FetchResponseMsg, _> = message else {
                return;
            };
            let id = message.request_id();
            let is_end = matches!(message, FetchResponseMsg::ProcessResponseEOF(..));
            let mut answers = answers.lock().unwrap();
            if let Some(answer) = answers.get_mut(&id) {
                answer.next(message);
            }
            if is_end {
                answers.remove(&id);
            }
        })?;
        Ok(Self {
            site,
            given_loads,
            queue: Queue {
                to_page,
                waiting: Arc::default(),
                in_channel: Arc::default(),
                network,
            },
            known_media: KnownMedia::default(),
            running,
            shared_channel,
        })
    }

    /// Returns the channel that the network code has to send the answer to, if there can be one.
    pub(crate) fn expect(&self, request: &RequestBuilder, page: Page) -> Option<Page> {
        let mut answer = self.answer(request, page);
        if let Entry::Vacant(place) = self.running.lock().unwrap().entry(request.id) {
            place.insert(answer);
            return Some(self.shared_channel.clone());
        }
        // A redirected page load keeps its id, and its first answer may not have ended yet.
        if request.mode != RequestMode::Navigate {
            return None;
        }
        GenericCallback::new(move |message| {
            if let Ok(message) = message {
                answer.next(message);
            }
        })
        .ok()
    }

    fn answer(&self, request: &RequestBuilder, page: Page) -> Answer {
        let page_load = request
            .pipeline_id
            .filter(|_| request.mode == RequestMode::Navigate)
            .map(|id| (self.given_loads.clone(), id));
        Answer {
            page,
            page_load,
            filter: AnswerFilter::new(
                self.site.clone(),
                request.url.url(),
                request.destination,
                &request.mode,
                self.known_media.clone(),
            ),
            queue: self.queue.clone(),
            has_started: false,
            is_stopped: false,
            outlives_page: request.keep_alive,
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.running.lock().unwrap().len()
    }

    /// The process has ended. Returns the requests that have to end with it.
    pub(crate) fn end(&self) -> Vec<RequestId> {
        let running = self.running.lock().unwrap();
        let ended = running.iter().filter(|(_, answer)| !answer.outlives_page);
        ended.map(|(id, _)| *id).collect()
    }

    /// The process wants no more of these.
    pub(crate) fn cut_off(&self, ids: &[RequestId]) {
        let mut running = self.running.lock().unwrap();
        for id in ids {
            if let Some(answer) = running.get_mut(id) {
                answer.filter.cut_off();
            }
        }
    }
}
