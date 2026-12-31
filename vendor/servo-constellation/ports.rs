/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which process may use which message ports and broadcast channels, and which ids it may give to
//! new pages and frames.
//!
//! The constellation routes messages by ids that the processes send. This remembers which process
//! each id was given to, so that a process can't use the ports of others.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ipc_channel::ipc;
use log::{error, warn};
use servo_base::id::{
    BroadcastChannelRouterId, MessagePortId, MessagePortRouterId, NamespaceIndex,
    PipelineNamespaceId, ScriptEventLoopId,
};
use servo_constellation_traits::{
    MessagePortImpl, PortMessageTask, ScriptToConstellationMessage, StructuredSerializedData,
};
use servo_url::ImmutableOrigin;

use crate::gate::SendAnswer;
use crate::posted_data;
use crate::site::Site;

type Refused = &'static str;

const NOT_GIVEN: Refused = "it's about a port that the process wasn't given";
const NOT_ITS_ROUTER: Refused = "it's about a router of another process";
const OTHER_SITE: Refused = "it's about another site";
const TOO_MANY: Refused = "the process has too many ports";
const TOO_MANY_ROUTERS: Refused =
    "too many of its pages and workers use ports, broadcast channels or animations";

/// How deep ports can be inside messages that wait in other ports.
const MOST_NESTED: usize = 16;

/// How many ports a process can have. Its pages can still use new ones among themselves after that.
const MOST_PORTS: usize = 100_000;

/// How many closed ports are kept for a process. After that the oldest ones are forgotten.
const MOST_CLOSED: usize = 1000;

/// How many pages and workers of a process can have ports, how many can have broadcast channels,
/// and how many workers can have animations. Each keeps a file open in the browser process.
const MOST_ROUTERS: usize = 500;

/// How many bytes a process can send to ports that are on their way to another page. Once a port
/// has arrived they all go there in one message, and `ipc-channel` gives up a channel when 128 MB
/// wait there. As much can wait to be copied for several pages.
const MOST_WAITING: usize = 96 * 1024 * 1024;

/// How much can wait to be copied from all processes together, also from ended ones.
const MOST_COPIED: usize = 512 * 1024 * 1024;

/// What each message that is copied for several pages counts for besides its size.
const WEIGHT_OF_COPIED: usize = 512;

/// Copying goes on once less than this waits for the page that got the last one, or after this
/// time. All pages of a process get their storage events through one channel, and too much at once
/// would make `ipc-channel` give it up.
const MOST_IN_CHANNEL: usize = 32 * 1024 * 1024;
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// A page process.
#[derive(Clone, Debug)]
pub(crate) struct Process {
    pub(crate) id: ScriptEventLoopId,
    pub(crate) site: Site,
}

/// A message that waits for a port, and which process it counts for.
type WaitingMessage = (Option<ScriptEventLoopId>, PortMessageTask);

/// The messages that wait for a port.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    /// These had already reached a page that has sent the port on, so they are older than the others.
    returned: VecDeque<WaitingMessage>,
    others: VecDeque<WaitingMessage>,
}

impl Queue {
    pub(crate) fn add(&mut self, message: WaitingMessage, comes_back: bool) {
        let queue = if comes_back {
            &mut self.returned
        } else {
            &mut self.others
        };
        queue.push_back(message);
    }

    pub(crate) fn drop_from(&mut self, process: ScriptEventLoopId) {
        for queue in [&mut self.returned, &mut self.others] {
            queue.retain(|(sender, _)| *sender != Some(process));
        }
    }

    pub(crate) fn take(&mut self) -> VecDeque<PortMessageTask> {
        let Self { returned, others } = std::mem::take(self);
        returned
            .into_iter()
            .chain(others)
            .map(|(_, task)| task)
            .collect()
    }
}

#[derive(Debug)]
/// The state used by MessagePortInfo to represent the various states the port can be in.
pub(crate) enum TransferState {
    /// The port is currently managed by a given global,
    /// identified by its router id.
    Managed(MessagePortRouterId),
    /// The port is currently in-transfer,
    /// and incoming tasks should be buffered until it becomes managed again.
    TransferInProgress(Queue),
    /// A global has requested the transfer to be completed,
    /// it's pending a confirmation of either failure or success to complete the transfer.
    CompletionInProgress(MessagePortRouterId),
    /// While a completion of a transfer was in progress, the port was shipped,
    /// hence the transfer failed to complete.
    /// We start buffering incoming messages,
    /// while awaiting the return of the previous buffer from the global
    /// that failed to complete the transfer, which has this router.
    CompletionFailed(MessagePortRouterId, Queue),
    /// While a completion failed, another global requested to complete the transfer.
    /// We are still buffering messages, and awaiting the return of the buffer from the global who failed.
    CompletionRequested {
        failed: MessagePortRouterId,
        next: MessagePortRouterId,
        queue: Queue,
    },
}

impl TransferState {
    /// The router of the page that has the port, or has to return its messages.
    pub(crate) fn router(&self) -> Option<MessagePortRouterId> {
        match self {
            Self::Managed(router)
            | Self::CompletionInProgress(router)
            | Self::CompletionFailed(router, _)
            | Self::CompletionRequested { failed: router, .. } => Some(*router),
            Self::TransferInProgress(_) => None,
        }
    }

    /// The messages that wait for the port, if they have to.
    pub(crate) fn queue(&mut self) -> Option<&mut Queue> {
        match self {
            Self::Managed(_) | Self::CompletionInProgress(_) => None,
            Self::TransferInProgress(queue)
            | Self::CompletionFailed(_, queue)
            | Self::CompletionRequested { queue, .. } => Some(queue),
        }
    }

    /// The page with the router `from` couldn't complete a transfer, and returns the messages that
    /// it got with the port. If another page waits for them, this gives its router and all
    /// messages.
    pub(crate) fn take_back(
        &mut self,
        from: MessagePortRouterId,
        mut returned: VecDeque<WaitingMessage>,
    ) -> Option<(MessagePortRouterId, VecDeque<PortMessageTask>)> {
        match self {
            Self::CompletionFailed(failed, queue) if *failed == from => {
                // The returned ones are older.
                returned.append(&mut queue.returned);
                queue.returned = returned;
                *self = Self::TransferInProgress(std::mem::take(queue));
                None
            }
            Self::CompletionRequested {
                failed,
                next,
                queue,
            } if *failed == from => {
                let next = *next;
                returned.append(&mut queue.returned);
                queue.returned = returned;
                let messages = queue.take();
                *self = Self::CompletionInProgress(next);
                Some((next, messages))
            }
            // Another page can have the port by now, so it stays.
            _ => {
                warn!("Unexpected port transfer failed message received");
                None
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Ports {
    /// Which process makes the ids in each namespace.
    namespaces: HashMap<PipelineNamespaceId, Namespace>,
    routers: HashMap<MessagePortRouterId, ScriptEventLoopId>,
    /// Closed ports stay here for a while, because pages can still send them on.
    ports: HashMap<MessagePortId, Port>,
    /// An ended process stays until nothing from it waits any more, not even an empty list.
    held: HashMap<ScriptEventLoopId, Held>,
    /// To make room, what waits for these ports from these processes has to go. It isn't counted
    /// any more.
    pub(crate) given_up: Vec<(MessagePortId, ScriptEventLoopId)>,
    /// Who sent the message that was checked last, and how much shared memory is in it.
    pub(crate) sender: Option<ScriptEventLoopId>,
    shared: usize,
    broadcast_routers: HashMap<BroadcastChannelRouterId, (ScriptEventLoopId, ImmutableOrigin)>,
    /// How many bytes from each process wait to be copied for several pages. An ended process
    /// stays until all of it is sent.
    copied: HashMap<ScriptEventLoopId, Arc<AtomicUsize>>,
}

/// What is gone with the processes that have ended.
pub(crate) struct Gone {
    pub(crate) ports: Vec<MessagePortId>,
    pub(crate) routers: Vec<MessagePortRouterId>,
    pub(crate) broadcast_routers: Vec<BroadcastChannelRouterId>,
}

struct Namespace {
    process: ScriptEventLoopId,
    /// The numbers of the last page, frame and port that were made with an id from here.
    last_page: u32,
    last_frame: u32,
    last_port: u32,
}

/// What is kept for a process.
#[derive(Default)]
struct Held {
    ports: usize,
    /// How many bytes from this process wait for ports.
    waiting: usize,
    /// The ports that they wait for, starting with the one that something waits for the longest.
    waiting_for: BTreeMap<u64, MessagePortId>,
    /// The number for the next one of these.
    next_place: u64,
    /// The oldest first.
    closed: VecDeque<MessagePortId>,
}

struct Port {
    /// The processes that the port was given to, the current one last. The number counts up each
    /// time the port moves on, and this is the last one for each process.
    holders: Vec<(ScriptEventLoopId, usize)>,
    /// Set while the port is in a message to another port.
    sent_to: Option<SentTo>,
    partner: Option<MessagePortId>,
    /// The processes that were given the partner. Their messages can still arrive after the
    /// partner has moved on or closed.
    senders: Vec<Process>,
    /// The last holder. If it has ended, the process that gets the port with a message.
    counts_for: ScriptEventLoopId,
    is_closed: bool,
    waiting: Vec<Waiting>,
}

/// What waits for a port from one process.
struct Waiting {
    process: ScriptEventLoopId,
    size: usize,
    /// The number of the port in `waiting_for`.
    place: u64,
}

/// The message goes to whichever process has `port`, and that can change until it's read.
#[derive(Clone, Copy)]
struct SentTo {
    port: MessagePortId,
    /// The number of the holder that `port` had at that moment.
    since: usize,
}

impl Port {
    fn is_held_by(&self, process: &Process) -> bool {
        self.holders.last().is_some_and(|(id, _)| *id == process.id)
    }

    fn was_given_to(&self, process: &Process, since: usize) -> bool {
        self.holders
            .iter()
            .any(|(id, number)| *id == process.id && *number >= since)
    }
}

/// Checks that the process can have one more router. `routers` says which process has each one.
pub(crate) fn check_routers(
    from: ScriptEventLoopId,
    routers: impl Iterator<Item = ScriptEventLoopId>,
) -> Result<(), Refused> {
    (routers.filter(|process| *process == from).count() < MOST_ROUTERS)
        .then_some(())
        .ok_or(TOO_MANY_ROUTERS)
}

/// Where a message with ports in it goes.
#[derive(Clone, Copy)]
enum Destination<'a> {
    /// None if the message doesn't arrive.
    Process(Option<&'a Process>),
    Port(MessagePortId),
}

impl Ports {
    pub(crate) fn add_namespace(&mut self, id: PipelineNamespaceId, process: ScriptEventLoopId) {
        let namespace = Namespace {
            process,
            last_page: 0,
            last_frame: 0,
            last_port: 0,
        };
        self.namespaces.insert(id, namespace);
    }

    /// Forgets the processes that have ended.
    pub(crate) fn keep_only(&mut self, running: &HashSet<ScriptEventLoopId>) -> Gone {
        self.namespaces
            .retain(|_, namespace| running.contains(&namespace.process));
        self.copied
            .retain(|process, size| running.contains(process) || size.load(Ordering::Relaxed) > 0);
        let ids: Vec<_> = self.ports.keys().copied().collect();
        let mut ports = vec![];
        for id in ids {
            if self.keep(id, running).is_none() {
                self.forget(id);
                ports.push(id);
            }
        }
        self.limit_left(running);
        self.held
            .retain(|process, held| running.contains(process) || !held.waiting_for.is_empty());
        Gone {
            ports,
            routers: self
                .routers
                .extract_if(|_, process| !running.contains(process))
                .map(|(id, _)| id)
                .collect(),
            broadcast_routers: self
                .broadcast_routers
                .extract_if(|_, (process, _)| !running.contains(process))
                .map(|(id, _)| id)
                .collect(),
        }
    }

    /// Counts a port again after a process has ended. None if the port has to go.
    fn keep(&mut self, id: MessagePortId, running: &HashSet<ScriptEventLoopId>) -> Option<()> {
        let process = self.running_holder(id, running)?;
        self.check_room(process, &[id]).ok()?;
        self.count_for(process, id);
        Some(())
    }

    /// If too much waits from ended processes, the one that left the most loses it.
    fn limit_left(&mut self, running: &HashSet<ScriptEventLoopId>) {
        loop {
            let left = self
                .held
                .iter()
                .filter(|(process, _)| !running.contains(process));
            let all: usize = left.clone().map(|(_, held)| held.waiting).sum();
            let Some((&process, most)) = left.max_by_key(|(_, held)| held.waiting) else {
                return;
            };
            if all <= MOST_WAITING {
                return;
            }
            for port in most.waiting_for.values().copied().collect::<Vec<_>>() {
                self.give_up(port, process);
            }
        }
    }

    /// The process that a port counts for. If that has ended, the one that gets the port with a
    /// message.
    fn running_holder(
        &self,
        id: MessagePortId,
        running: &HashSet<ScriptEventLoopId>,
    ) -> Option<ScriptEventLoopId> {
        let mut port = self.ports.get(&id)?;
        for _ in 0..=MOST_NESTED {
            let sent_to = match port.sent_to {
                Some(sent_to) => Some(self.ports.get(&sent_to.port)?),
                None => None,
            };
            if running.contains(&port.counts_for) {
                return Some(port.counts_for);
            }
            port = sent_to?;
        }
        None
    }

    fn count_for(&mut self, process: ScriptEventLoopId, id: MessagePortId) {
        let Some(port) = self.ports.get_mut(&id) else {
            return;
        };
        if let Some(held) = self.held.get_mut(&port.counts_for) {
            held.ports -= 1;
        }
        port.counts_for = process;
        self.held.entry(process).or_default().ports += 1;
    }

    fn forget(&mut self, id: MessagePortId) {
        self.stop_waiting(id);
        if let Some(port) = self.ports.remove(&id)
            && let Some(held) = self.held.get_mut(&port.counts_for)
        {
            held.ports -= 1;
        }
    }

    /// Counts a message that several pages get. The result sends it to all of them, which is a lot
    /// of work if the message is large.
    pub(crate) fn copy<R: Send + 'static>(
        &mut self,
        from: ScriptEventLoopId,
        size: usize,
        receivers: Vec<R>,
        send: impl Fn(R) + Send + 'static,
    ) -> Result<SendAnswer, Refused> {
        let size = size + WEIGHT_OF_COPIED + receivers.capacity() * size_of::<R>();
        let copied = self.copied.values();
        let all: usize = copied.map(|size| size.load(Ordering::Relaxed)).sum();
        let copied = self.copied.entry(from).or_default();
        if copied.load(Ordering::Relaxed) + size > MOST_WAITING || all + size > MOST_COPIED {
            return Err("too much waits to be copied for several pages");
        }
        copied.fetch_add(size, Ordering::Relaxed);
        let copied = copied.clone();
        Ok(Box::new(move || {
            for receiver in receivers {
                send(receiver);
                let waiting = ipc::waiting_after_last_send();
                let start = Instant::now();
                while waiting.bytes() > MOST_IN_CHANNEL && start.elapsed() < LONGEST_WAIT {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            drop(send);
            copied.fetch_sub(size, Ordering::Relaxed);
        }))
    }

    /// Counts the message that was checked last, because it has to wait for the port.
    pub(crate) fn count_waiting(&mut self, id: MessagePortId, size: usize) -> Result<(), Refused> {
        // Messages are only checked if pages have their own processes.
        let (Some(sender), Some(port)) = (self.sender, self.ports.get_mut(&id)) else {
            return Ok(());
        };
        if port.is_closed {
            return Ok(());
        }
        let size = size + self.shared;
        let held = self.held.entry(sender).or_default();
        if held.waiting + size > MOST_WAITING {
            return Err("too much from the process waits for ports");
        }
        held.waiting += size;
        let mut waiting = port.waiting.iter_mut();
        match waiting.find(|waiting| waiting.process == sender) {
            Some(waiting) => waiting.size += size,
            None => {
                let place = held.next_place;
                held.next_place += 1;
                held.waiting_for.insert(place, id);
                port.waiting.push(Waiting {
                    process: sender,
                    size,
                    place,
                });
            }
        }
        Ok(())
    }

    /// Makes room for the message that was checked last, which goes to the port `id`. Gives up
    /// messages from the same process that have waited for other ports for longer, because those
    /// may never arrive. If that isn't enough, it gives up none.
    pub(crate) fn make_room(&mut self, id: MessagePortId, size: usize) {
        let Some((sender, held)) = self
            .sender
            .and_then(|sender| Some((sender, self.held.get(&sender)?)))
        else {
            return;
        };
        let mut waiting = held.waiting + size + self.shared;
        let mut older = vec![];
        for port in held.waiting_for.values().take_while(|port| **port != id) {
            if waiting <= MOST_WAITING {
                break;
            }
            let mut sizes = self
                .ports
                .get(port)
                .into_iter()
                .flat_map(|port| &port.waiting);
            let own = sizes.find(|waiting| waiting.process == sender);
            waiting -= own.map_or(0, |waiting| waiting.size);
            older.push(*port);
        }
        if waiting <= MOST_WAITING {
            for port in older {
                self.give_up(port, sender);
            }
        }
    }

    fn give_up(&mut self, id: MessagePortId, process: ScriptEventLoopId) {
        self.stop_waiting_if(id, |waiting| waiting.process == process);
        self.given_up.push((id, process));
    }

    /// Nothing waits for the port any more.
    pub(crate) fn stop_waiting(&mut self, id: MessagePortId) {
        self.stop_waiting_if(id, |_| true);
    }

    fn stop_waiting_if(&mut self, id: MessagePortId, stops: impl Fn(&Waiting) -> bool) {
        let Some(port) = self.ports.get_mut(&id) else {
            return;
        };
        for waiting in port.waiting.extract_if(.., |waiting| stops(waiting)) {
            if let Some(held) = self.held.get_mut(&waiting.process) {
                held.waiting -= waiting.size;
                held.waiting_for.remove(&waiting.place);
            }
        }
    }

    /// Checks a message of the process `from`, and notes who gets the ports in it. A message to
    /// another page goes to the process `to`.
    pub(crate) fn check(
        &mut self,
        from: &Process,
        to: Option<&Process>,
        message: &mut ScriptToConstellationMessage,
    ) -> Result<(), Refused> {
        self.sender = Some(from.id);
        self.shared = 0;
        match message {
            ScriptToConstellationMessage::NewMessagePortRouter(router, _) => {
                self.check_new_id(router.namespace_id, from)?;
                check_routers(from.id, self.routers.values().copied())?;
                match self.routers.entry(*router) {
                    Entry::Occupied(_) => Err("the id for the new router is taken"),
                    Entry::Vacant(entry) => {
                        entry.insert(from.id);
                        Ok(())
                    }
                }
            }
            ScriptToConstellationMessage::RemoveMessagePortRouter(router) => {
                self.check_router(router, from)?;
                self.routers.remove(router);
                Ok(())
            }
            ScriptToConstellationMessage::NewMessagePort(router, port) => {
                self.check_router(router, from)?;
                self.use_id(from, *port, |namespace| &mut namespace.last_port)?;
                let held = self.held.entry(from.id).or_default();
                if held.ports >= MOST_PORTS {
                    return Err(TOO_MANY);
                }
                held.ports += 1;
                let new = Port {
                    holders: vec![(from.id, 0)],
                    sent_to: None,
                    partner: None,
                    senders: vec![],
                    counts_for: from.id,
                    is_closed: false,
                    waiting: vec![],
                };
                self.ports.insert(*port, new);
                Ok(())
            }
            ScriptToConstellationMessage::EntanglePorts(one, other) => {
                self.entangle(from, *one, *other)
            }
            ScriptToConstellationMessage::DisentanglePorts(port, partner) => {
                self.disentangle(from, *port, partner)
            }
            ScriptToConstellationMessage::MessagePortShipped(port) => self.take(from, *port),
            ScriptToConstellationMessage::CompleteMessagePortTransfer(router, ports) => {
                self.check_router(router, from)?;
                // One that is gone doesn't hold up the others.
                let asked = ports.len();
                ports.retain(|port| self.take(from, *port).is_ok());
                (asked == 0 || !ports.is_empty())
                    .then_some(())
                    .ok_or(NOT_GIVEN)
            }
            // The process may have sent these ports on in the meantime.
            ScriptToConstellationMessage::MessagePortTransferResult(router, ports, failed) => {
                if let Some(router) = router {
                    self.check_router(router, from)?;
                }
                let asked = ports.len() + failed.len();
                ports.retain(|port| self.had(from, port));
                failed.retain(|port, _| self.had(from, port));
                if asked > 0 && ports.is_empty() && failed.is_empty() {
                    return Err(NOT_GIVEN);
                }
                for (port, info) in &mut *failed {
                    self.shared = 0;
                    let mut size = 0;
                    info.port_message_queue.retain_mut(|task| {
                        if let Err(reason) = self.check_task(from, *port, task, 0) {
                            error!("Dropped a returned message of a page process: {reason}");
                            return false;
                        }
                        size += posted_data::heap_size(&mut task.data);
                        true
                    });
                    self.make_room(*port, size);
                    // The port itself has to go on, because another page waits for it.
                    if let Err(reason) = self.count_waiting(*port, size) {
                        error!("Dropped messages that came back from a page process: {reason}");
                        info.port_message_queue.clear();
                    }
                }
                for (port, _) in &self.given_up {
                    if let Some(info) = failed.get_mut(port) {
                        info.port_message_queue.clear();
                    }
                }
                Ok(())
            }
            ScriptToConstellationMessage::RerouteMessagePort(port, task, _) => {
                self.check_task(from, *port, task, 0)
            }
            ScriptToConstellationMessage::PostMessage { data, .. } => {
                // Before any of the ports is given away.
                if let Some(to) = to {
                    self.check_room(to.id, &posted_data::ports(data))?;
                }
                self.check_data(from, data, Destination::Process(to), 0)
            }
            ScriptToConstellationMessage::ForwardDOMMessage(message, _) => {
                if !from.site.may_act_as(&message.origin) {
                    return Err(OTHER_SITE);
                }
                // Service workers can't use ports yet.
                self.check_data(from, &mut message.data, Destination::Process(None), 0)
            }

            ScriptToConstellationMessage::NewBroadcastChannelRouter(router, _, origin) => {
                self.check_new_id(router.namespace_id, from)?;
                let routers = self.broadcast_routers.values();
                check_routers(from.id, routers.map(|(process, _)| *process))?;
                match self.broadcast_routers.entry(*router) {
                    Entry::Occupied(_) => Err("the id for the new router is taken"),
                    Entry::Vacant(entry) => {
                        entry.insert((from.id, origin.clone()));
                        Ok(())
                    }
                }
            }
            ScriptToConstellationMessage::RemoveBroadcastChannelRouter(router, origin) => {
                self.check_broadcast_router(router, origin, from)?;
                self.broadcast_routers.remove(router);
                Ok(())
            }
            ScriptToConstellationMessage::NewBroadcastChannelNameInRouter(router, _, origin)
            | ScriptToConstellationMessage::RemoveBroadcastChannelNameInRouter(router, _, origin) => {
                self.check_broadcast_router(router, origin, from)
            }
            ScriptToConstellationMessage::ScheduleBroadcast(router, message) => {
                self.check_broadcast_router(router, &message.origin, from)?;
                posted_data::check(&message.data)
            }

            ScriptToConstellationMessage::ScriptNewIFrame(load) => {
                self.use_id(from, load.info.new_pipeline_id, |namespace| {
                    &mut namespace.last_page
                })?;
                self.use_id(from, load.info.browsing_context_id, |namespace| {
                    &mut namespace.last_frame
                })
            }
            ScriptToConstellationMessage::ScriptLoadedURLInIFrame(load) => {
                self.use_id(from, load.info.new_pipeline_id, |namespace| {
                    &mut namespace.last_page
                })
            }
            _ => Ok(()),
        }
    }

    /// Checks the id of a new page, frame or port. A process counts its ids up, so one that isn't
    /// higher than the last one was used before, even if nothing has it any more.
    fn use_id<T>(
        &mut self,
        from: &Process,
        id: NamespaceIndex<T>,
        last: impl Fn(&mut Namespace) -> &mut u32,
    ) -> Result<(), Refused> {
        self.check_new_id(id.namespace_id, from)?;
        let last = self.namespaces.get_mut(&id.namespace_id).map(last);
        match last {
            Some(last) if *last < id.index.0.get() => {
                *last = id.index.0.get();
                Ok(())
            }
            _ => Err("the new id was used before"),
        }
    }

    /// Otherwise a process could take the ids that another one is about to use.
    fn check_new_id(&self, namespace: PipelineNamespaceId, from: &Process) -> Result<(), Refused> {
        self.namespaces
            .get(&namespace)
            .is_some_and(|namespace| namespace.process == from.id)
            .then_some(())
            .ok_or("the new id is one for another process")
    }

    fn check_router(&self, router: &MessagePortRouterId, from: &Process) -> Result<(), Refused> {
        (self.routers.get(router) == Some(&from.id))
            .then_some(())
            .ok_or(NOT_ITS_ROUTER)
    }

    fn check_broadcast_router(
        &self,
        router: &BroadcastChannelRouterId,
        origin: &ImmutableOrigin,
        from: &Process,
    ) -> Result<(), Refused> {
        match self.broadcast_routers.get(router) {
            Some((process, own)) if *process == from.id => {
                (own == origin).then_some(()).ok_or(OTHER_SITE)
            }
            _ => Err(NOT_ITS_ROUTER),
        }
    }

    fn had(&self, from: &Process, id: &MessagePortId) -> bool {
        self.ports
            .get(id)
            .is_some_and(|port| port.was_given_to(from, 0))
    }

    /// Checks that `from` has the port, or gets it with a message that was sent to it.
    fn take(&mut self, from: &Process, id: MessagePortId) -> Result<(), Refused> {
        let port = self.ports.get(&id).ok_or(NOT_GIVEN)?;
        let given = match port.sent_to {
            None => port.is_held_by(from),
            // A process that sends a port on can still be reading what came in through it.
            Some(SentTo { port, since }) => self
                .ports
                .get(&port)
                .is_some_and(|port| port.was_given_to(from, since)),
        };
        if !given {
            return Err(NOT_GIVEN);
        }
        self.check_room(from.id, &[id])?;
        self.give(from, id);
        Ok(())
    }

    /// Checks that a process can get these ports. Only half of the limit is for ports from others,
    /// so that they can't use up all of it.
    fn check_room(&self, to: ScriptEventLoopId, ids: &[MessagePortId]) -> Result<(), Refused> {
        let new = ids
            .iter()
            .filter_map(|id| self.ports.get(id))
            .filter(|port| port.counts_for != to)
            .count();
        let ports = self.held.get(&to).map_or(0, |held| held.ports);
        (new == 0 || ports + new <= MOST_PORTS / 2)
            .then_some(())
            .ok_or(TOO_MANY)
    }

    fn give(&mut self, to: &Process, id: MessagePortId) {
        let Some(port) = self.ports.get_mut(&id) else {
            return;
        };
        port.sent_to = None;
        if !port.is_held_by(to) {
            let number = port.holders.last().map_or(0, |(_, number)| number + 1);
            port.holders.retain(|(id, _)| *id != to.id);
            port.holders.push((to.id, number));
        }
        if let Some(partner) = port.partner.and_then(|id| self.ports.get_mut(&id))
            && !partner.senders.iter().any(|sender| sender.id == to.id)
        {
            partner.senders.push(to.clone());
        }
        self.count_for(to.id, id);
    }

    fn entangle(
        &mut self,
        from: &Process,
        one: MessagePortId,
        other: MessagePortId,
    ) -> Result<(), Refused> {
        for id in [one, other] {
            self.take(from, id)?;
            if self
                .ports
                .get(&id)
                .is_none_or(|port| port.partner.is_some())
                || one == other
            {
                return Err("the ports can't be a pair");
            }
        }
        for (id, partner) in [(one, other), (other, one)] {
            if let Some(port) = self.ports.get_mut(&id) {
                port.partner = Some(partner);
                port.senders = vec![from.clone()];
            }
        }
        Ok(())
    }

    fn disentangle(
        &mut self,
        from: &Process,
        id: MessagePortId,
        claimed_partner: &mut Option<MessagePortId>,
    ) -> Result<(), Refused> {
        self.take(from, id)?;
        let partner = self.ports.get(&id).and_then(|port| port.partner);
        if partner.is_none() {
            // Both sides can close at the same moment. Then there's nothing left to tell the other.
            *claimed_partner = None;
        } else if claimed_partner.is_some() && *claimed_partner != partner {
            return Err("the ports aren't a pair");
        }
        for id in [Some(id), partner].into_iter().flatten() {
            if let Some(port) = self.ports.get_mut(&id) {
                port.partner = None;
            }
        }

        self.close_port(id);
        Ok(())
    }

    /// Nobody uses the port any more.
    pub(crate) fn close_port(&mut self, id: MessagePortId) {
        self.stop_waiting(id);
        if let Some(port) = self.ports.get_mut(&id)
            && !port.is_closed
        {
            port.is_closed = true;
            let closed = &mut self.held.entry(port.counts_for).or_default().closed;
            closed.push_back(id);
            if closed.len() > MOST_CLOSED
                && let Some(oldest) = closed.pop_front()
            {
                self.forget(oldest);
            }
        }
    }

    /// Checks a message to the port `id`. It's from a process that has the partner, or it comes
    /// back from one that had the port itself, but sent it on before the message arrived. That one
    /// could make the message up, so pages don't get to see the origin.
    fn check_task(
        &mut self,
        from: &Process,
        id: MessagePortId,
        task: &mut PortMessageTask,
        depth: usize,
    ) -> Result<(), Refused> {
        // The partner may have come in a message that nothing else was heard about yet.
        if let Some(partner) = self.ports.get(&id).and_then(|port| port.partner) {
            let _ = self.take(from, partner);
        }
        let port = self.ports.get(&id).ok_or(NOT_GIVEN)?;
        let sends = port.senders.iter().any(|sender| sender.id == from.id);
        if !sends && !port.was_given_to(from, 0) {
            return Err(NOT_GIVEN);
        }
        let is_own = sends && from.site.may_act_as(&task.origin);
        let comes_back = port.was_given_to(from, 0)
            && port
                .senders
                .iter()
                .any(|sender| sender.site.may_act_as(&task.origin));
        if !is_own && !comes_back {
            return Err(OTHER_SITE);
        }
        self.check_data(from, &mut task.data, Destination::Port(id), depth)
    }

    fn check_data(
        &mut self,
        from: &Process,
        data: &mut StructuredSerializedData,
        to: Destination,
        depth: usize,
    ) -> Result<(), Refused> {
        posted_data::check(data)?;
        self.shared += posted_data::shared_size(data);
        for (id, port) in data.ports.iter_mut().flatten() {
            self.check_transfer(from, *id, port, to, depth)?;
        }
        for stream in data
            .transform_streams
            .iter_mut()
            .flat_map(HashMap::values_mut)
        {
            for (id, port) in [&mut stream.readable, &mut stream.writable] {
                self.check_transfer(from, *id, port, to, depth)?;
            }
        }
        Ok(())
    }

    fn check_transfer(
        &mut self,
        from: &Process,
        id: MessagePortId,
        port: &mut MessagePortImpl,
        to: Destination,
        depth: usize,
    ) -> Result<(), Refused> {
        if depth == MOST_NESTED {
            return Err("there are too many ports inside each other");
        }
        self.take(from, id)?;

        // The process that gets the port trusts what it says about itself, so it's made again
        // here. These two take the messages that wait in it.
        let was_enabled = port.enabled();
        port.complete_transfer(VecDeque::new());
        let waiting = port.start().unwrap_or_default();
        let mut remade = MessagePortImpl::new(id);
        if port.entangled_port_id().is_some()
            && let Some(partner) = self.ports.get(&id).and_then(|port| port.partner)
        {
            remade.entangle(partner);
        }
        for mut task in waiting {
            self.check_task(from, id, &mut task, depth + 1)?;
            remade.handle_incoming(task);
        }
        remade.set_has_been_shipped();
        if was_enabled {
            remade.start();
        }
        *port = remade;

        match to {
            Destination::Process(Some(process)) => self.give(process, id),
            Destination::Process(None) => {}
            Destination::Port(parent) if parent == id => {
                return Err("a port can't be sent through itself");
            }
            Destination::Port(parent) => {
                let since = self
                    .ports
                    .get(&parent)
                    .and_then(|parent| parent.holders.last())
                    .map_or(0, |(_, number)| *number);
                if let Some(port) = self.ports.get_mut(&id) {
                    port.sent_to = Some(SentTo {
                        port: parent,
                        since,
                    });
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::ops::Deref;

    use euclid::default::Size2D;
    use pixels::SharedSnapshot;
    use servo_base::generic_channel::GenericCallback;
    use servo_base::id::{Index, TEST_BROWSING_CONTEXT_ID, TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
    use servo_constellation_traits::{
        BroadcastChannelMsg, IFrameLoadInfo, IFrameLoadInfoWithData, LoadData,
        NavigationHistoryBehavior, PortTransferInfo, SerializableImageBitmap,
    };
    use servo_url::ServoUrl;

    use super::*;

    const A: &str = "https://a.example";
    const B: &str = "https://b.example";
    const C: &str = "https://c.example";

    fn origin(address: &str) -> ImmutableOrigin {
        ServoUrl::parse(address).unwrap().origin()
    }

    /// A process that makes ids in one namespace.
    struct TestProcess {
        process: Process,
        namespace: PipelineNamespaceId,
    }

    impl Deref for TestProcess {
        type Target = Process;

        fn deref(&self) -> &Process {
            &self.process
        }
    }

    fn process(number: u32, address: &str) -> TestProcess {
        let url = ServoUrl::parse(address).unwrap();
        TestProcess {
            process: Process {
                id: ScriptEventLoopId::new(),
                site: Site::for_load(&LoadData::new_for_new_unrelated_webview(url)),
            },
            namespace: PipelineNamespaceId(number),
        }
    }

    fn id<T>(maker: &TestProcess, index: u32) -> NamespaceIndex<T> {
        NamespaceIndex {
            namespace_id: maker.namespace,
            index: Index(NonZeroU32::new(index).unwrap(), std::marker::PhantomData),
        }
    }

    fn ports(processes: &[&TestProcess]) -> Ports {
        let mut ports = Ports::default();
        for process in processes {
            ports.add_namespace(process.namespace, process.id);
            let callback = GenericCallback::new(|_| {}).unwrap();
            let router =
                ScriptToConstellationMessage::NewMessagePortRouter(id(process, 1), callback);
            ports.send(process, router).unwrap();
        }
        ports
    }

    /// A port on its way, as an honest process sends it.
    fn in_transit(id: MessagePortId, partner: MessagePortId) -> MessagePortImpl {
        let mut port = MessagePortImpl::new(id);
        port.entangle(partner);
        port.start();
        port.set_has_been_shipped();
        port
    }

    fn with_ports(ports: Vec<MessagePortImpl>) -> StructuredSerializedData {
        let ids: Vec<_> = ports.iter().map(|port| *port.message_port_id()).collect();
        let ports = ids.iter().copied().zip(ports).collect();
        StructuredSerializedData {
            serialized: posted_data::tests::transferring(&ids),
            ports: (!ids.is_empty()).then_some(ports),
            ..Default::default()
        }
    }

    fn task(from: &str, ports: Vec<MessagePortImpl>) -> PortMessageTask {
        PortMessageTask {
            origin: origin(from),
            data: with_ports(ports),
        }
    }

    impl Ports {
        fn send(
            &mut self,
            from: &Process,
            mut message: ScriptToConstellationMessage,
        ) -> Result<(), Refused> {
            self.check(from, None, &mut message)
        }

        /// What a page does for `new MessageChannel()`.
        fn channel(&mut self, from: &TestProcess, first: u32) -> (MessagePortId, MessagePortId) {
            let (one, other) = (id(from, first), id(from, first + 1));
            for port in [one, other] {
                self.send(
                    from,
                    ScriptToConstellationMessage::NewMessagePort(id(from, 1), port),
                )
                .unwrap();
            }
            self.send(
                from,
                ScriptToConstellationMessage::EntanglePorts(one, other),
            )
            .unwrap();
            (one, other)
        }

        /// Sends ports to another page, and returns what that page gets.
        fn post(
            &mut self,
            from: &Process,
            to: &Process,
            ports: Vec<MessagePortImpl>,
        ) -> Result<StructuredSerializedData, Refused> {
            for port in &ports {
                self.ship(from, *port.message_port_id())?;
            }
            let mut message = ScriptToConstellationMessage::PostMessage {
                target: TEST_BROWSING_CONTEXT_ID,
                source: TEST_PIPELINE_ID,
                target_origin: None,
                source_origin: ImmutableOrigin::new_opaque(),
                data: with_ports(ports),
            };
            self.check(from, Some(to), &mut message)?;
            let ScriptToConstellationMessage::PostMessage { data, .. } = message else {
                unreachable!();
            };
            Ok(data)
        }

        fn ship(&mut self, from: &Process, port: MessagePortId) -> Result<(), Refused> {
            self.send(from, ScriptToConstellationMessage::MessagePortShipped(port))
        }

        fn complete(&mut self, from: &TestProcess, port: MessagePortId) -> Result<(), Refused> {
            self.send(
                from,
                ScriptToConstellationMessage::CompleteMessagePortTransfer(id(from, 1), vec![port]),
            )
        }

        fn route(
            &mut self,
            from: &Process,
            to: MessagePortId,
            task: PortMessageTask,
        ) -> Result<(), Refused> {
            self.send(
                from,
                ScriptToConstellationMessage::RerouteMessagePort(to, task, false),
            )
        }

        fn close(
            &mut self,
            from: &Process,
            port: MessagePortId,
            partner: Option<MessagePortId>,
        ) -> Result<(), Refused> {
            self.send(
                from,
                ScriptToConstellationMessage::DisentanglePorts(port, partner),
            )
        }
    }

    #[test]
    fn a_port_can_go_to_another_site_and_be_used_there() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let (kept, given) = ports.channel(&a, 10);
        // This one was sent before the other page has the port.
        ports.route(&a, given, task(A, vec![])).unwrap();
        ports.post(&a, &b, vec![in_transit(given, kept)]).unwrap();
        ports.complete(&b, given).unwrap();
        ports
            .send(
                &b,
                ScriptToConstellationMessage::MessagePortTransferResult(
                    Some(id(&b, 1)),
                    vec![given],
                    Default::default(),
                ),
            )
            .unwrap();
        ports.route(&a, given, task(A, vec![])).unwrap();
        ports.route(&b, kept, task(B, vec![])).unwrap();

        // Both close at the same moment, and each still names the other.
        ports.close(&b, given, Some(kept)).unwrap();
        ports.close(&a, kept, Some(given)).unwrap();
        // A page can still send a closed port on.
        ports.post(&b, &a, vec![in_transit(given, kept)]).unwrap();
    }

    #[test]
    fn processes_cant_use_the_ports_of_others() {
        let (a, b, c) = (process(1, A), process(2, B), process(3, C));
        let mut ports = ports(&[&a, &b, &c]);
        let (kept, given) = ports.channel(&a, 10);
        let (own, own_other) = ports.channel(&c, 10);
        ports.post(&a, &b, vec![in_transit(given, kept)]).unwrap();

        for port in [kept, given] {
            assert!(ports.ship(&c, port).is_err());
            assert!(ports.complete(&c, port).is_err());
            assert!(ports.route(&c, port, task(C, vec![])).is_err());
            assert!(ports.close(&c, port, None).is_err());
            // Not by way of a port of its own either.
            assert!(ports.close(&c, own, Some(port)).is_err());
            assert!(
                ports
                    .send(&c, ScriptToConstellationMessage::EntanglePorts(own, port))
                    .is_err()
            );
            let stolen = in_transit(port, own);
            assert!(ports.route(&c, own_other, task(C, vec![stolen])).is_err());
            let failed = PortTransferInfo {
                port_message_queue: VecDeque::new(),
                disentangled: false,
            };
            assert!(
                ports
                    .send(
                        &c,
                        ScriptToConstellationMessage::MessagePortTransferResult(
                            None,
                            vec![],
                            [(port, failed)].into_iter().collect(),
                        ),
                    )
                    .is_err()
            );
        }
        // The page that sent the port on can't take it back.
        assert!(ports.complete(&a, given).is_err());
        assert!(ports.close(&a, given, None).is_err());
        assert!(ports.complete(&b, given).is_ok());
    }

    #[test]
    fn processes_cant_use_the_routers_or_ids_of_others() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let new_port = ScriptToConstellationMessage::NewMessagePort;
        let new_router = |router| {
            let callback = GenericCallback::new(|_| {}).unwrap();
            ScriptToConstellationMessage::NewMessagePortRouter(router, callback)
        };
        assert!(ports.send(&b, new_port(id(&a, 1), id(&b, 10))).is_err());
        assert!(ports.send(&b, new_port(id(&b, 1), id(&a, 10))).is_err());
        assert!(ports.send(&b, new_router(id(&a, 1))).is_err());
        assert!(ports.send(&b, new_router(id(&a, 2))).is_err());
        assert!(
            ports
                .send(
                    &b,
                    ScriptToConstellationMessage::RemoveMessagePortRouter(id(&a, 1))
                )
                .is_err()
        );
        // Ids that nobody has heard of do no harm.
        assert!(ports.ship(&b, id(&b, 99)).is_err());
        assert!(ports.close(&b, id(&b, 99), Some(id(&a, 99))).is_err());
        assert!(ports.route(&b, id(&b, 99), task(B, vec![])).is_err());
        assert!(ports.send(&a, new_port(id(&a, 1), id(&a, 10))).is_ok());
        assert!(ports.send(&a, new_port(id(&a, 1), id(&a, 10))).is_err());
    }

    #[test]
    fn messages_that_arrive_late_come_back() {
        let (a, b, c) = (process(1, A), process(2, B), process(3, C));
        let mut ports = ports(&[&a, &b, &c]);
        let (kept, given) = ports.channel(&a, 10);
        let (inner, inner_other) = ports.channel(&a, 20);
        ports.post(&a, &b, vec![in_transit(given, kept)]).unwrap();
        ports.complete(&b, given).unwrap();
        let late = || task(A, vec![in_transit(inner, inner_other)]);
        ports.ship(&a, inner).unwrap();
        ports.route(&a, given, late()).unwrap();
        ports.post(&b, &c, vec![in_transit(given, kept)]).unwrap();

        // It was from A, and B can only say that because A has the other end.
        assert!(ports.route(&b, given, task(C, vec![])).is_err());
        ports.route(&b, given, late()).unwrap();
        ports.complete(&c, given).unwrap();
        ports.complete(&c, inner).unwrap();
        assert!(ports.complete(&b, inner).is_err());
    }

    #[test]
    fn a_port_that_came_through_another_port_stays_when_that_one_leaves() {
        let (a, b, c) = (process(1, A), process(2, B), process(3, C));
        let mut ports = ports(&[&a, &b, &c]);
        let (kept, given) = ports.channel(&a, 10);
        let (inner, inner_other) = ports.channel(&a, 20);
        ports.post(&a, &b, vec![in_transit(given, kept)]).unwrap();
        ports.ship(&a, inner).unwrap();
        let message = task(A, vec![in_transit(inner, inner_other)]);
        ports.route(&a, given, message).unwrap();
        ports.close(&a, kept, Some(given)).unwrap();

        // B reads the message, and sends the port that it came through on.
        ports.post(&b, &c, vec![in_transit(given, kept)]).unwrap();
        assert!(ports.complete(&a, inner).is_err());
        ports.complete(&b, inner).unwrap();
        ports.route(&b, inner_other, task(B, vec![])).unwrap();
    }

    #[test]
    fn ports_are_made_again_on_the_way() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let (secret, _) = ports.channel(&b, 10);
        let (kept, given) = ports.channel(&a, 10);

        // A process can say that its port is paired with one of the page that gets it.
        let mut lying = MessagePortImpl::new(id(&a, 99));
        lying.entangle(secret);
        lying.close();
        let mut data = with_ports(vec![in_transit(given, kept)]);
        data.ports.as_mut().unwrap().insert(given, lying);
        ports
            .check_data(&a, &mut data, Destination::Process(Some(&b)), 0)
            .unwrap();
        let port = &data.ports.unwrap()[&given];
        assert_eq!(*port.message_port_id(), given);
        assert_eq!(port.entangled_port_id(), Some(kept));

        // The page that gets the data relies on finding all of its objects.
        let (kept, given) = ports.channel(&a, 15);
        let mut data = with_ports(vec![in_transit(given, kept)]);
        data.ports = None;
        assert!(
            ports
                .check_data(&a, &mut data, Destination::Process(Some(&b)), 0)
                .is_err()
        );

        // Messages that wait in an honest port are kept.
        let (kept, given) = ports.channel(&a, 20);
        let mut waiting = in_transit(given, kept);
        waiting.handle_incoming(task(A, vec![]));
        let mut data = ports.post(&a, &b, vec![waiting]).unwrap();
        let port = data.ports.as_mut().unwrap().get_mut(&given).unwrap();
        assert!(port.enabled());
        port.complete_transfer(VecDeque::new());
        assert_eq!(port.start().unwrap().len(), 1);

        // But they can't say that they're from another site.
        let (kept, given) = ports.channel(&a, 30);
        let mut waiting = in_transit(given, kept);
        waiting.handle_incoming(task(C, vec![]));
        assert!(ports.post(&a, &b, vec![waiting]).is_err());
    }

    #[test]
    fn ports_inside_each_other_have_a_limit() {
        let a = process(1, A);
        let mut ports = ports(&[&a]);
        let (kept, given) = ports.channel(&a, 10);
        ports.ship(&a, given).unwrap();
        let itself = task(A, vec![in_transit(given, kept)]);
        assert!(ports.route(&a, given, itself).is_err());

        let mut inside = vec![];
        for number in 1..=MOST_NESTED as u32 + 1 {
            let (kept, given) = ports.channel(&a, 10 + 2 * number);
            let mut port = in_transit(given, kept);
            port.handle_incoming(task(A, inside));
            inside = vec![port];
        }
        assert!(ports.post(&a, &a, inside).is_err());
    }

    #[test]
    fn broadcasts_stay_with_the_origin_of_their_router() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let new = |router, address| {
            let callback = GenericCallback::new(|_| {}).unwrap();
            ScriptToConstellationMessage::NewBroadcastChannelRouter(
                router,
                callback,
                origin(address),
            )
        };
        let broadcast_data = |router, address, serialized| {
            let message = BroadcastChannelMsg {
                origin: origin(address),
                channel_name: "name".to_owned(),
                data: StructuredSerializedData {
                    serialized,
                    ..Default::default()
                },
            };
            ScriptToConstellationMessage::ScheduleBroadcast(router, message)
        };
        let whole = || posted_data::tests::transferring(&[]);
        let broadcast = |router, address| broadcast_data(router, address, whole());
        let router = id(&a, 5);
        assert!(ports.send(&b, new(router, B)).is_err());
        ports.send(&a, new(router, A)).unwrap();
        ports.send(&a, broadcast(router, A)).unwrap();
        assert!(ports.send(&a, broadcast_data(router, A, vec![])).is_err());
        assert!(ports.send(&b, broadcast(router, A)).is_err());
        assert!(ports.send(&b, broadcast(router, B)).is_err());
        assert!(
            ports
                .send(&a, broadcast(router, "https://www.a.example"))
                .is_err()
        );
        let remove =
            || ScriptToConstellationMessage::RemoveBroadcastChannelRouter(router, origin(A));
        assert!(ports.send(&b, remove()).is_err());
        ports.send(&a, remove()).unwrap();
    }

    #[test]
    fn new_pages_and_frames_have_new_ids() {
        let (a, b) = (process(2, A), process(3, B));
        let mut ports = ports(&[&a, &b]);
        let load = |page, frame| IFrameLoadInfoWithData {
            info: IFrameLoadInfo {
                parent_pipeline_id: id(&a, 1),
                browsing_context_id: frame,
                webview_id: TEST_WEBVIEW_ID,
                new_pipeline_id: page,
                is_private: false,
                inherited_secure_context: None,
                history_handling: NavigationHistoryBehavior::Push,
                target_snapshot_params: Default::default(),
                name: None,
            },
            load_data: LoadData::new_for_new_unrelated_webview(ServoUrl::parse(A).unwrap()),
            old_pipeline_id: None,
            viewport_details: Default::default(),
        };
        let new = |page, frame| ScriptToConstellationMessage::ScriptNewIFrame(load(page, frame));
        let next =
            |page, frame| ScriptToConstellationMessage::ScriptLoadedURLInIFrame(load(page, frame));
        // Frames and pages of one process have numbers from the same row.
        ports.send(&a, new(id(&a, 5), id(&a, 4))).unwrap();
        ports.send(&a, next(id(&a, 7), id(&a, 4))).unwrap();
        ports.send(&a, new(id(&a, 9), id(&a, 8))).unwrap();

        for page in [id(&a, 5), id(&a, 9), id(&b, 10)] {
            assert!(ports.send(&a, next(page, id(&a, 4))).is_err());
            assert!(ports.send(&a, new(page, id(&a, 20))).is_err());
        }
        assert!(ports.send(&a, new(id(&a, 11), id(&a, 8))).is_err());
        assert!(ports.send(&a, new(id(&a, 12), id(&b, 13))).is_err());
        // These namespaces are for ids that the browser makes itself.
        for number in [0, 1] {
            let browser = process(number, A);
            assert!(ports.send(&a, next(id(&browser, 1000), id(&a, 4))).is_err());
            assert!(
                ports
                    .send(&a, new(id(&a, 1000 + number), id(&browser, 1000)))
                    .is_err()
            );
        }
        ports.send(&b, new(id(&b, 5), id(&b, 4))).unwrap();
    }

    #[test]
    fn ports_are_forgotten_with_their_process() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let (kept, given) = ports.channel(&a, 10);
        ports.post(&a, &b, vec![in_transit(given, kept)]).unwrap();
        assert_eq!(ports.keep_only(&HashSet::from([b.id])).ports, [kept]);
        assert!(!ports.ports.contains_key(&kept));
        assert!(!ports.routers.contains_key(&id(&a, 1)));
        ports.complete(&b, given).unwrap();
        assert_eq!(ports.keep_only(&HashSet::new()).ports, [given]);
        assert!(ports.ports.is_empty() && ports.namespaces.is_empty());
    }

    /// A port that is on its way from one process to another.
    fn on_its_way(ports: &mut Ports, from: &TestProcess, to: &Process) -> MessagePortId {
        on_its_way_from(ports, from, to, 10)
    }

    fn on_its_way_from(
        ports: &mut Ports,
        from: &TestProcess,
        to: &Process,
        first: u32,
    ) -> MessagePortId {
        let (kept, given) = ports.channel(from, first);
        ports.post(from, to, vec![in_transit(given, kept)]).unwrap();
        given
    }

    /// What the constellation does with a message to a port on its way.
    fn send_waiting(
        ports: &mut Ports,
        from: &Process,
        to: MessagePortId,
        data: StructuredSerializedData,
    ) -> Result<(), Refused> {
        let mut message = ScriptToConstellationMessage::RerouteMessagePort(
            to,
            PortMessageTask {
                origin: origin(A),
                data,
            },
            false,
        );
        ports.check(from, None, &mut message)?;
        let ScriptToConstellationMessage::RerouteMessagePort(_, mut task, _) = message else {
            unreachable!();
        };
        ports.count_waiting(to, posted_data::heap_size(&mut task.data))
    }

    fn megabytes(count: u32) -> StructuredSerializedData {
        StructuredSerializedData {
            serialized: posted_data::tests::text(count << 20),
            ..Default::default()
        }
    }

    #[test]
    fn what_waits_for_ports_has_a_limit() {
        let (a, b, c) = (process(1, A), process(2, B), process(3, A));
        let mut ports = ports(&[&a, &b, &c]);
        let given = on_its_way(&mut ports, &a, &b);
        let other = on_its_way(&mut ports, &c, &b);
        for _ in 0..2 {
            for size in [40, 40, 1] {
                send_waiting(&mut ports, &a, given, megabytes(size)).unwrap();
            }
            assert!(send_waiting(&mut ports, &a, given, megabytes(40)).is_err());
            assert!(ports.held[&a.id].waiting >= 81 << 20);
            // Other processes can still send.
            send_waiting(&mut ports, &c, other, megabytes(40)).unwrap();
            ports.stop_waiting(other);
            ports.stop_waiting(given);
        }

        // Closing the port lets go of its messages too.
        send_waiting(&mut ports, &a, given, megabytes(40)).unwrap();
        ports.close(&b, given, None).unwrap();
        assert!(ports.held.values().all(|held| held.waiting == 0));
    }

    #[test]
    fn what_waits_longest_makes_room() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let given: Vec<_> = (0..3)
            .map(|number| {
                let (kept, given) = ports.channel(&a, 10 + 2 * number);
                ports.post(&a, &b, vec![in_transit(given, kept)]).unwrap();
                send_waiting(&mut ports, &a, given, megabytes(25)).unwrap();
                given
            })
            .collect();
        // The first one arrives, and is on its way again after the others.
        ports.stop_waiting(given[0]);
        send_waiting(&mut ports, &a, given[0], megabytes(25)).unwrap();

        assert!(send_waiting(&mut ports, &a, given[2], megabytes(40)).is_err());
        ports.make_room(given[2], 40 << 20);
        assert_eq!(std::mem::take(&mut ports.given_up), [(given[1], a.id)]);
        send_waiting(&mut ports, &a, given[2], megabytes(40)).unwrap();
        // A port doesn't lose its own older messages, and nothing is lost if that's no use.
        for (port, size) in [(given[2], 40), (given[0], 90), (given[1], 97)] {
            ports.make_room(port, size << 20);
            assert!(ports.given_up.is_empty());
        }
        assert_eq!(ports.held[&a.id].waiting >> 20, 90);

        // Messages that come back make room too.
        let task = PortMessageTask {
            origin: origin(A),
            data: megabytes(20),
        };
        let info = PortTransferInfo {
            port_message_queue: VecDeque::from([task]),
            disentangled: false,
        };
        let mut message = ScriptToConstellationMessage::MessagePortTransferResult(
            Some(id(&a, 1)),
            vec![],
            [(given[1], info)].into_iter().collect(),
        );
        ports.check(&a, None, &mut message).unwrap();
        let ScriptToConstellationMessage::MessagePortTransferResult(_, _, back) = message else {
            unreachable!();
        };
        assert_eq!(back[&given[1]].port_message_queue.len(), 1);
        assert_eq!(ports.given_up, [(given[2], a.id)]);
    }

    #[test]
    fn messages_inside_ports_and_images_count_too() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let given = on_its_way(&mut ports, &a, &b);
        let mut first = 20;
        let mut with_inside = |ports: &mut Ports, data| {
            let (inner, inner_other) = ports.channel(&a, first);
            first += 2;
            let mut port = in_transit(inner, inner_other);
            port.handle_incoming(PortMessageTask {
                origin: origin(A),
                data,
            });
            with_ports(vec![port])
        };
        let message = with_inside(&mut ports, megabytes(40));
        send_waiting(&mut ports, &a, given, message).unwrap();
        assert!(ports.held[&a.id].waiting >= 40 << 20);
        ports.stop_waiting(given);

        let image = SerializableImageBitmap {
            bitmap_data: SharedSnapshot::cleared(Size2D::new(1024, 1024)),
        };
        let data = StructuredSerializedData {
            image_bitmaps: Some([(id(&a, 1), image)].into_iter().collect()),
            ..megabytes(0)
        };
        let message = with_inside(&mut ports, data);
        send_waiting(&mut ports, &a, given, message).unwrap();
        assert!(ports.held[&a.id].waiting >= 4 << 20);
    }

    #[test]
    fn messages_that_come_back_count_for_the_process_that_returns_them() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let given = on_its_way(&mut ports, &a, &b);
        ports.complete(&b, given).unwrap();
        let mut come_back = |sizes: &[u32]| {
            let tasks = sizes.iter().map(|size| PortMessageTask {
                origin: origin(A),
                data: megabytes(*size),
            });
            let info = PortTransferInfo {
                port_message_queue: tasks.collect(),
                disentangled: false,
            };
            let mut message = ScriptToConstellationMessage::MessagePortTransferResult(
                None,
                vec![],
                [(given, info)].into_iter().collect(),
            );
            ports.check(&b, None, &mut message).unwrap();
            let ScriptToConstellationMessage::MessagePortTransferResult(_, _, failed) = message
            else {
                unreachable!();
            };
            (
                failed[&given].port_message_queue.len(),
                ports.held[&b.id].waiting >> 20,
            )
        };
        assert_eq!(come_back(&[40, 40]), (2, 80));
        // The port gets on without them.
        assert_eq!(come_back(&[10, 10]), (0, 80));
    }

    #[test]
    fn what_ended_processes_left_waiting_has_a_limit() {
        let b = process(1, B);
        let mut ports = ports(&[&b]);
        let running = HashSet::from([b.id]);
        let mut leave = |number, size| {
            let a = process(number, A);
            ports.add_namespace(a.namespace, a.id);
            let callback = GenericCallback::new(|_| {}).unwrap();
            let router = ScriptToConstellationMessage::NewMessagePortRouter(id(&a, 1), callback);
            ports.send(&a, router).unwrap();
            let given = on_its_way(&mut ports, &a, &b);
            send_waiting(&mut ports, &a, given, megabytes(size)).unwrap();
            // The port itself stays.
            assert!(!ports.keep_only(&running).ports.contains(&given));
            let given_up = std::mem::take(&mut ports.given_up);
            let waiting: usize = ports.held.values().map(|held| held.waiting).sum();
            ((given, a.id), given_up, waiting >> 20)
        };
        let (most, given_up, _) = leave(2, 90);
        assert!(given_up.is_empty());
        let (small, given_up, waiting) = leave(3, 2);
        assert!(given_up.is_empty() && waiting == 92);
        // The one that left the most loses its messages, and not the last one.
        let (_, given_up, waiting) = leave(4, 5);
        assert_eq!((given_up, waiting), (vec![most], 7));

        // The page still gets the others.
        ports.complete(&b, small.0).unwrap();
        ports.stop_waiting(small.0);
        ports.keep_only(&running);
        assert!(!ports.held.contains_key(&small.1));
        ports.keep_only(&HashSet::new());
        assert!(ports.held.is_empty());
    }

    #[test]
    fn late_messages_of_ended_processes_have_a_limit() {
        let b = process(1, B);
        let mut ports = ports(&[&b]);
        let running = HashSet::from([b.id]);
        for number in 2..4 {
            let a = process(number, A);
            ports.add_namespace(a.namespace, a.id);
            let callback = GenericCallback::new(|_| {}).unwrap();
            let router = ScriptToConstellationMessage::NewMessagePortRouter(id(&a, 1), callback);
            ports.send(&a, router).unwrap();
            let returned = on_its_way(&mut ports, &a, &b);
            let given = on_its_way_from(&mut ports, &a, &b, 20);
            // It returns a port that no messages came with, and ends.
            ports.count_waiting(returned, 0).unwrap();
            ports.keep_only(&running);
            send_waiting(&mut ports, &a, given, megabytes(60)).unwrap();
            ports.stop_waiting(returned);
        }
        ports.keep_only(&running);
        let waiting: usize = ports.held.values().map(|held| held.waiting).sum();
        assert_eq!((waiting >> 20, ports.given_up.len()), (60, 1));
    }

    #[test]
    fn making_room_leaves_the_messages_of_others_alone() {
        let (a, b, c) = (process(1, A), process(2, B), process(3, A));
        let mut ports = ports(&[&a, &b, &c]);
        // `c` gets one end of the channel, and both of them send to the other end.
        let (kept, shared) = ports.channel(&a, 10);
        ports.post(&a, &b, vec![in_transit(shared, kept)]).unwrap();
        send_waiting(&mut ports, &a, shared, megabytes(2)).unwrap();
        ports.post(&a, &c, vec![in_transit(kept, shared)]).unwrap();
        ports.complete(&c, kept).unwrap();
        send_waiting(&mut ports, &c, shared, megabytes(1)).unwrap();

        let own = on_its_way_from(&mut ports, &c, &b, 20);
        send_waiting(&mut ports, &c, own, megabytes(60)).unwrap();
        assert!(send_waiting(&mut ports, &c, own, megabytes(35)).is_err());
        ports.make_room(own, 35 << 20);
        assert_eq!(ports.given_up, [(shared, c.id)]);
        assert_eq!(ports.held[&a.id].waiting >> 20, 2);
        assert_eq!(ports.held[&c.id].waiting >> 20, 60);
        ports.stop_waiting(shared);
        assert_eq!(ports.held[&a.id].waiting, 0);
    }

    #[test]
    fn processes_have_a_limited_number_of_ports() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let new = |number| ScriptToConstellationMessage::NewMessagePort(id(&a, 1), id(&a, number));
        let send = |ports: &mut Ports, number| {
            let port = in_transit(id(&a, number), id(&a, number));
            ports.post(&a, &b, vec![port])
        };
        for number in 1..=MOST_PORTS as u32 {
            ports.send(&a, new(number)).unwrap();
        }
        let next = MOST_PORTS as u32 + 1;
        assert!(ports.send(&a, new(next)).is_err());

        let half = MOST_PORTS as u32 / 2;
        for number in 1..=half {
            send(&mut ports, number).unwrap();
        }
        assert_eq!(send(&mut ports, half + 1).unwrap_err(), TOO_MANY);
        // It wasn't given to the page that never hears about it.
        assert!(ports.complete(&b, id(&a, half + 1)).is_err());
        // The other process can still make some, and this one has room again.
        ports.channel(&b, 10);
        ports.send(&a, new(next + 1)).unwrap();
        assert_eq!(ports.held[&a.id].ports, MOST_PORTS / 2 + 1);

        assert_eq!(
            ports.keep_only(&HashSet::from([b.id])).ports.len(),
            MOST_PORTS / 2 + 1
        );
        assert_eq!(ports.held[&b.id].ports, ports.ports.len());
    }

    #[test]
    fn ports_inside_messages_count_for_the_process_that_gets_them() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let given = on_its_way(&mut ports, &a, &b);
        let (inner, inner_other) = ports.channel(&a, 20);
        let message = with_ports(vec![in_transit(inner, inner_other)]);
        send_waiting(&mut ports, &a, given, message).unwrap();
        assert_eq!(ports.held[&b.id].ports, 1);
        let gone = ports.keep_only(&HashSet::from([b.id])).ports;
        assert!(!gone.contains(&given) && !gone.contains(&inner));
        assert_eq!(ports.held[&b.id].ports, 2);
        ports.complete(&b, inner).unwrap();
        assert_eq!(ports.held[&b.id].ports, 2);
    }

    #[test]
    fn the_oldest_closed_ports_are_forgotten() {
        let a = process(1, A);
        let mut ports = ports(&[&a]);
        let first: MessagePortId = id(&a, 10);
        for number in 0..=MOST_CLOSED as u32 {
            assert!(number == 0 || ports.ports.contains_key(&first));
            let (one, other) = ports.channel(&a, 10 + 2 * number);
            ports.close(&a, one, Some(other)).unwrap();
            // Only the first time counts.
            ports.close(&a, one, None).unwrap();
        }
        assert!(!ports.ports.contains_key(&first));
        assert_eq!(ports.held[&a.id].ports, ports.ports.len());
        // Nobody can make a forgotten one again.
        let again = ScriptToConstellationMessage::NewMessagePort(id(&a, 1), first);
        assert!(ports.send(&a, again).is_err());
    }

    #[test]
    fn a_port_that_moves_a_lot_stays_small() {
        let (a, b, c) = (process(1, A), process(2, B), process(3, C));
        let mut ports = ports(&[&a, &b, &c]);
        let (kept, given) = ports.channel(&a, 10);
        for _ in 0..1000 {
            ports.post(&a, &b, vec![in_transit(given, kept)]).unwrap();
            ports.post(&b, &a, vec![in_transit(given, kept)]).unwrap();
        }
        assert_eq!(ports.ports[&given].holders.len(), 2);
        assert!(ports.complete(&b, given).is_err());
        assert!(ports.complete(&c, given).is_err());
        ports.complete(&a, given).unwrap();
    }

    #[test]
    fn a_port_that_is_gone_does_not_hold_up_the_others() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let good = on_its_way(&mut ports, &a, &b);
        let gone = id(&a, 99);
        let mut message =
            ScriptToConstellationMessage::CompleteMessagePortTransfer(id(&b, 1), vec![gone, good]);
        ports.check(&b, None, &mut message).unwrap();
        let ScriptToConstellationMessage::CompleteMessagePortTransfer(_, left) = message else {
            unreachable!();
        };
        assert_eq!(left, [good]);

        let empty = || PortTransferInfo {
            port_message_queue: VecDeque::new(),
            disentangled: false,
        };
        let mut message = ScriptToConstellationMessage::MessagePortTransferResult(
            Some(id(&b, 1)),
            vec![gone, good],
            [(gone, empty()), (good, empty())].into_iter().collect(),
        );
        ports.check(&b, None, &mut message).unwrap();
        let ScriptToConstellationMessage::MessagePortTransferResult(_, done, failed) = message
        else {
            unreachable!();
        };
        assert_eq!(done, [good]);
        assert!(failed.keys().eq([&good]));
    }

    #[test]
    fn a_message_with_a_port_that_is_gone_does_not_hold_up_the_others() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let given = on_its_way(&mut ports, &a, &b);
        ports.complete(&b, given).unwrap();
        let gone = in_transit(id(&a, 98), id(&a, 99));
        let returned = PortTransferInfo {
            port_message_queue: [task(A, vec![gone]), task(A, vec![])].into(),
            disentangled: false,
        };
        let mut message = ScriptToConstellationMessage::MessagePortTransferResult(
            None,
            vec![],
            [(given, returned)].into_iter().collect(),
        );
        ports.check(&b, None, &mut message).unwrap();
        let ScriptToConstellationMessage::MessagePortTransferResult(_, _, failed) = message else {
            unreachable!();
        };
        assert_eq!(failed[&given].port_message_queue.len(), 1);
    }

    #[test]
    fn a_page_cant_take_a_port_from_the_next_one() {
        let b = process(1, B);
        let (router, next): (MessagePortRouterId, MessagePortRouterId) = (id(&b, 1), id(&b, 2));
        let messages = |count| (0..count).map(|_| (None, task(A, vec![]))).collect();
        let sent = |count| Queue {
            others: messages(count),
            ..Default::default()
        };
        // Nothing was asked back in these, or not from this page.
        for mut state in [
            TransferState::Managed(router),
            TransferState::CompletionInProgress(router),
            TransferState::TransferInProgress(sent(1)),
            TransferState::CompletionFailed(next, sent(1)),
            TransferState::CompletionRequested {
                failed: next,
                next: router,
                queue: sent(1),
            },
        ] {
            let before = format!("{state:?}");
            assert!(state.take_back(router, messages(2)).is_none());
            assert_eq!(format!("{state:?}"), before);
        }

        let mut state = TransferState::CompletionFailed(router, sent(1));
        assert!(state.take_back(router, messages(2)).is_none());
        assert!(matches!(state, TransferState::TransferInProgress(_)));
        assert_eq!(state.queue().unwrap().take().len(), 3);

        // The returned messages are older.
        let mut state = TransferState::CompletionRequested {
            failed: router,
            next,
            queue: Queue {
                returned: [(None, task(A, vec![]))].into(),
                others: [(None, task(B, vec![]))].into(),
            },
        };
        let returned = [(None, task(C, vec![]))].into();
        let (receiver, all) = state.take_back(router, returned).unwrap();
        assert_eq!(receiver, next);
        assert!(
            all.iter()
                .map(|task| &task.origin)
                .eq(&[C, A, B].map(origin))
        );
        assert!(matches!(state, TransferState::CompletionInProgress(router) if router == next));
    }

    #[test]
    fn processes_have_a_limited_number_of_routers() {
        let (a, b) = (process(1, A), process(2, A));
        let mut ports = ports(&[&a, &b]);
        let new = |maker, number| {
            let callback = GenericCallback::new(|_| {}).unwrap();
            ScriptToConstellationMessage::NewMessagePortRouter(id(maker, number), callback)
        };
        let new_broadcast = |maker, number| {
            let callback = GenericCallback::new(|_| {}).unwrap();
            let router = id(maker, number);
            ScriptToConstellationMessage::NewBroadcastChannelRouter(router, callback, origin(A))
        };
        // Each process has one router for ports from the start.
        let most = MOST_ROUTERS as u32;
        for number in 1..=most {
            ports.send(&a, new_broadcast(&a, number)).unwrap();
            if number > 1 {
                ports.send(&a, new(&a, number)).unwrap();
            }
        }
        assert!(ports.send(&a, new(&a, most + 1)).is_err());
        assert!(ports.send(&a, new_broadcast(&a, most + 1)).is_err());
        ports.send(&b, new(&b, 2)).unwrap();
        ports.send(&b, new_broadcast(&b, 2)).unwrap();
        // A page that closes makes room.
        let remove = ScriptToConstellationMessage::RemoveMessagePortRouter(id(&a, 2));
        ports.send(&a, remove).unwrap();
        ports.send(&a, new(&a, most + 1)).unwrap();

        let gone = ports.keep_only(&HashSet::from([b.id]));
        assert_eq!(gone.routers.len(), MOST_ROUTERS);
        assert_eq!(gone.broadcast_routers.len(), MOST_ROUTERS);
        assert_eq!((ports.routers.len(), ports.broadcast_routers.len()), (2, 1));
    }

    #[test]
    fn what_waits_to_be_copied_has_a_limit() {
        let (a, b) = (process(1, A), process(2, B));
        let mut ports = ports(&[&a, &b]);
        let (sender, sent) = std::sync::mpsc::channel();
        let copy = |ports: &mut Ports, from: &Process, megabytes: usize| {
            let sender = sender.clone();
            ports.copy(from.id, megabytes << 20, vec![1, 2], move |receiver| {
                sender.send(receiver).unwrap()
            })
        };
        for _ in 0..2 {
            let waiting = [40, 40].map(|size| copy(&mut ports, &a, size).unwrap());
            assert!(copy(&mut ports, &a, 40).is_err());
            // Others can still send, and there's room again once the messages are gone.
            copy(&mut ports, &b, 40).unwrap()();
            for send in waiting {
                send();
            }
            assert!(sent.try_iter().eq([1, 2, 1, 2, 1, 2]));
        }

        // Many small ones count too.
        let mut small = vec![];
        while let Ok(send) = copy(&mut ports, &a, 0) {
            small.push(send);
        }
        assert!(small.len() <= MOST_WAITING / WEIGHT_OF_COPIED);
        small.into_iter().for_each(|send| send());

        // What ended processes sent still counts for all of them together.
        let mut left = vec![];
        let next = loop {
            let next = process(3, A);
            match copy(&mut ports, &next, 90) {
                Ok(send) => left.push(send),
                Err(_) => break next,
            }
            ports.keep_only(&HashSet::new());
        };
        assert_eq!(left.len(), 5);
        left.pop().unwrap()();
        copy(&mut ports, &next, 90).unwrap()();
        left.into_iter().for_each(|send| send());
        ports.keep_only(&HashSet::new());
        assert!(ports.copied.is_empty());
    }
}
