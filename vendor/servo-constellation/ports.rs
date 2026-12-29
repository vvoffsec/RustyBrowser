/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which process may use which message ports and broadcast channels, and which ids it may give to
//! new pages and frames.
//!
//! The constellation routes messages by ids that the processes send. This remembers which process
//! each id was given to, so that a process can't use the ports of others.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};

use servo_base::id::{
    BroadcastChannelRouterId, MessagePortId, MessagePortRouterId, NamespaceIndex,
    PipelineNamespaceId, ScriptEventLoopId,
};
use servo_constellation_traits::{
    MessagePortImpl, PortMessageTask, ScriptToConstellationMessage, StructuredSerializedData,
};
use servo_url::ImmutableOrigin;

use crate::posted_data;
use crate::site::Site;

type Refused = &'static str;

const NOT_GIVEN: Refused = "it's about a port that the process wasn't given";
const NOT_ITS_ROUTER: Refused = "it's about a router of another process";
const OTHER_SITE: Refused = "it's about another site";

/// How deep ports can be inside messages that wait in other ports.
const MOST_NESTED: usize = 16;

/// A page process.
#[derive(Clone, Debug)]
pub(crate) struct Process {
    pub(crate) id: ScriptEventLoopId,
    pub(crate) site: Site,
}

#[derive(Default)]
pub(crate) struct Ports {
    /// Which process makes the ids in each namespace.
    namespaces: HashMap<PipelineNamespaceId, Namespace>,
    routers: HashMap<MessagePortRouterId, ScriptEventLoopId>,
    /// Closed ports stay here until their process ends, because pages can still send them on.
    ports: HashMap<MessagePortId, Port>,
    broadcast_routers: HashMap<BroadcastChannelRouterId, (ScriptEventLoopId, ImmutableOrigin)>,
}

struct Namespace {
    process: ScriptEventLoopId,
    /// The numbers of the last page and the last frame that were made with an id from here.
    last_page: u32,
    last_frame: u32,
}

struct Port {
    /// The processes that the port was given to, the current one last.
    holders: Vec<ScriptEventLoopId>,
    /// Set while the port is in a message to another port.
    sent_to: Option<SentTo>,
    partner: Option<MessagePortId>,
    /// The processes that were given the partner. Their messages can still arrive after the
    /// partner has moved on or closed.
    senders: Vec<Process>,
}

/// The message goes to whichever process has `port`, and that can change until it's read.
#[derive(Clone, Copy)]
struct SentTo {
    port: MessagePortId,
    /// The place in the holders of `port` of the one that had it at that moment.
    since: usize,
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
        };
        self.namespaces.insert(id, namespace);
    }

    /// Forgets the processes that have ended.
    pub(crate) fn keep_only(&mut self, running: &HashSet<ScriptEventLoopId>) {
        self.namespaces
            .retain(|_, namespace| running.contains(&namespace.process));
        self.routers.retain(|_, process| running.contains(process));
        self.broadcast_routers
            .retain(|_, (process, _)| running.contains(process));
        let gone: Vec<_> = self
            .ports
            .iter()
            .filter(|(_, port)| match port.sent_to {
                Some(sent_to) => !self.ports.contains_key(&sent_to.port),
                None => port
                    .holders
                    .last()
                    .is_none_or(|last| !running.contains(last)),
            })
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            self.ports.remove(&id);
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
        match message {
            ScriptToConstellationMessage::NewMessagePortRouter(router, _) => {
                self.check_new_id(router.namespace_id, from)?;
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
                self.check_new_id(port.namespace_id, from)?;
                match self.ports.entry(*port) {
                    Entry::Occupied(_) => Err("the id for the new port is taken"),
                    Entry::Vacant(entry) => {
                        entry.insert(Port {
                            holders: vec![from.id],
                            sent_to: None,
                            partner: None,
                            senders: vec![],
                        });
                        Ok(())
                    }
                }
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
                ports.iter().try_for_each(|port| self.take(from, *port))
            }
            // The process may have sent these ports on in the meantime.
            ScriptToConstellationMessage::MessagePortTransferResult(router, ports, failed) => {
                if let Some(router) = router {
                    self.check_router(router, from)?;
                }
                for port in ports.iter().chain(failed.keys()) {
                    self.check_had(from, port)?;
                }
                for (port, info) in failed {
                    for task in &mut info.port_message_queue {
                        self.check_task(from, *port, task, 0)?;
                    }
                }
                Ok(())
            }
            ScriptToConstellationMessage::RerouteMessagePort(port, task) => {
                self.check_task(from, *port, task, 0)
            }
            ScriptToConstellationMessage::PostMessage { data, .. } => {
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

    /// Checks the id of a new page or frame. A process counts its ids up, so one that isn't higher
    /// than the last one was used before, even if nothing has it any more.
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
        let (process, router_origin) = self.broadcast_routers.get(router).ok_or(NOT_ITS_ROUTER)?;
        if *process != from.id {
            return Err(NOT_ITS_ROUTER);
        }
        (router_origin == origin).then_some(()).ok_or(OTHER_SITE)
    }

    fn check_had(&self, from: &Process, id: &MessagePortId) -> Result<(), Refused> {
        self.ports
            .get(id)
            .is_some_and(|port| port.holders.contains(&from.id))
            .then_some(())
            .ok_or(NOT_GIVEN)
    }

    /// Checks that `from` has the port, or gets it with a message that was sent to it.
    fn take(&mut self, from: &Process, id: MessagePortId) -> Result<(), Refused> {
        let port = self.ports.get(&id).ok_or(NOT_GIVEN)?;
        let given = match port.sent_to {
            None => port.holders.last() == Some(&from.id),
            // A process that sends a port on can still be reading what came in through it.
            Some(SentTo { port, since }) => self
                .ports
                .get(&port)
                .and_then(|port| port.holders.get(since..))
                .is_some_and(|holders| holders.contains(&from.id)),
        };
        if !given {
            return Err(NOT_GIVEN);
        }
        self.give(from, id);
        Ok(())
    }

    fn give(&mut self, to: &Process, id: MessagePortId) {
        let Some(port) = self.ports.get_mut(&id) else {
            return;
        };
        port.sent_to = None;
        if port.holders.last() != Some(&to.id) {
            port.holders.push(to.id);
        }
        if let Some(partner) = port.partner.and_then(|id| self.ports.get_mut(&id))
            && !partner.senders.iter().any(|sender| sender.id == to.id)
        {
            partner.senders.push(to.clone());
        }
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
        Ok(())
    }

    /// Checks a message to the port `id`. It's from a process that has the partner, or it comes
    /// back from one that had the port itself, but sent it on before the message arrived.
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
        if !sends && !port.holders.contains(&from.id) {
            return Err(NOT_GIVEN);
        }
        let is_own = sends && from.site.may_act_as(&task.origin);
        let comes_back = port.holders.contains(&from.id)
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
        if was_enabled {
            remade.start();
        }
        remade.set_has_been_shipped();
        if port.entangled_port_id().is_some()
            && let Some(partner) = self.ports.get(&id).and_then(|port| port.partner)
        {
            remade.entangle(partner);
        }
        for mut task in waiting {
            self.check_task(from, id, &mut task, depth + 1)?;
            remade.handle_incoming(task);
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
                    .map_or(0, |parent| parent.holders.len().saturating_sub(1));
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

    use servo_base::generic_channel::GenericCallback;
    use servo_base::id::{Index, TEST_BROWSING_CONTEXT_ID, TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
    use servo_constellation_traits::{
        BroadcastChannelMsg, IFrameLoadInfo, IFrameLoadInfoWithData, LoadData,
        NavigationHistoryBehavior, PortTransferInfo,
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
                ScriptToConstellationMessage::RerouteMessagePort(to, task),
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
        ports.keep_only(&HashSet::from([b.id]));
        assert!(!ports.ports.contains_key(&kept));
        assert!(!ports.routers.contains_key(&id(&a, 1)));
        ports.complete(&b, given).unwrap();
        ports.keep_only(&HashSet::new());
        assert!(ports.ports.is_empty() && ports.namespaces.is_empty());
    }
}
