//! Calls between two pages, anywhere in the world (WebRTC). All of the work for one, from finding a
//! way to the other side to the encryption, happens inside the page's own process. The browser process
//! only passes on what is encrypted already, see `sockets`.

mod crypto;
mod flow;
pub mod sdp;
mod servers;
pub mod sockets;

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, warn};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender, TryReceiveError};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::ChannelId;
pub use str0m::channel::{ChannelConfig, Reliability};
use str0m::format::Codec;
pub use str0m::media::Direction;
use str0m::media::{KeyframeRequestKind, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::stats::{MediaEgressStats, MediaIngressStats, PeerStats};
use str0m::{Candidate, Event as RtcEvent, IceConnectionState, Input, Output, Reason, Rtc};

pub use self::flow::{Count, Flow, Sending};
use self::flow::{Ear, Sender, share};
use self::sdp::{Kind, Line};
use self::servers::Search;
use self::sockets::{FromNetwork, ToNetwork, is_made_up};

/// What goes wrong if the page's side does something that doesn't fit.
#[derive(Debug)]
pub enum Trouble {
    /// Not now.
    Order(&'static str),
    /// Not with this description or address.
    Content(String),
}

impl From<str0m::RtcError> for Trouble {
    fn from(error: str0m::RtcError) -> Self {
        Self::Content(error.to_string())
    }
}

/// What a page wants to do with one track, in the order of its `RTCRtpTransceiver`s.
#[derive(Clone, Debug)]
pub struct Wish {
    /// None if the other side doesn't know of it yet.
    pub mid: Option<String>,
    pub is_sound: bool,
    pub direction: Direction,
    pub streams: Vec<String>,
    pub track: String,
    pub is_stopped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Connection {
    New,
    Checking,
    Connected,
    Disconnected,
    Failed,
}

#[derive(Debug)]
pub enum Event {
    /// An address of this side. None once all are found.
    Candidate(Option<String>),
    Connection(Connection),
    /// Everything that goes over the connection is encrypted from now on.
    Encrypted,
    /// The other side has opened this one.
    NewChannel(usize, ChannelConfig, u16),
    ChannelOpen(usize, u16),
    Message {
        channel: usize,
        is_text: bool,
        data: Vec<u8>,
    },
    /// Less waits to be sent than the page has asked for.
    ChannelLow(usize),
    ChannelClosed(usize),
    /// The first sound or picture has come in this part.
    Flows(String),
    /// The other side has left.
    Left,
}

/// How long it looks for a way at most.
const PATIENCE: Duration = Duration::from_secs(30);

/// How many bytes of messages can wait to be sent, as in Chrome.
const MOST_WAITING: usize = 16 * 1024 * 1024;

/// How much the way to the other side carries, until that is known. In bits per second.
const FIRST_RATE: u32 = 800_000;

/// From here on, numbers of channels aren't for the page. An offer with messages needs a channel, and
/// only the last one counts, so each offer gets one of its own that nobody uses.
const FIRST_UNUSED: u16 = 0x8000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For messages. Its number is its place in the list.
struct Channel {
    config: ChannelConfig,
    /// None until both sides have agreed to send messages.
    id: Option<ChannelId>,
    is_open: bool,
    /// The page knows it.
    is_closed: bool,
}

/// What goes through one part.
#[derive(Default)]
struct Part {
    sender: Option<Sender>,
    ear: Option<Ear>,
    sent: Option<MediaEgressStats>,
    received: Option<MediaIngressStats>,
}

/// How well a call goes. Counted once a second.
pub struct Numbers {
    pub all: Option<PeerStats>,
    /// Also how many bits per second it may take.
    pub sent: Vec<(MediaEgressStats, Count, u32)>,
    pub received: Vec<(MediaIngressStats, Count)>,
}

struct State {
    rtc: Rtc,
    /// What was offered last, and what the other side has to accept.
    offer: Option<(String, SdpPendingOffer)>,
    /// What the other side has offered, until it's accepted.
    remote_offer: Option<SdpOffer>,
    /// The answer to that, before the page's wishes are in it.
    answer: Option<String>,
    /// The last description of the other side.
    remote_lines: Vec<Line>,
    /// Addresses of the other side that came before its offer was accepted.
    early: Vec<Candidate>,
    channels: Vec<Channel>,
    /// How many offers had a channel that nobody uses.
    unused: u16,
    /// How many bytes the other side takes in one message.
    longest: usize,
    /// Whether the two sides have agreed to send messages.
    has_messages: bool,
    /// The other side didn't want them.
    are_messages_refused: bool,
    events: VecDeque<Event>,
    /// When it has to look again at the latest.
    next: Instant,
    wake: Option<GenericSender<FromNetwork>>,
    to_network: Option<GenericSender<ToNetwork>>,
    /// Of this side.
    addresses: Vec<SocketAddr>,
    search: Search,
    connection: Connection,
    /// Since when it looks for a way.
    searching: Option<Instant>,
    parts: HashMap<Mid, Part>,
    /// In bits per second.
    rate: u32,
    is_encrypted: bool,
    numbers: Option<PeerStats>,
    is_closed: bool,
}

/// One `RTCPeerConnection`.
pub struct Call {
    state: Arc<Mutex<State>>,
}

impl Drop for Call {
    fn drop(&mut self) {
        self.close();
    }
}

impl Default for Call {
    fn default() -> Self {
        let now = Instant::now();
        let config = Rtc::builder()
            .set_crypto_provider(crypto::PROVIDER.clone())
            .clear_codecs()
            .enable_opus(true, false)
            .enable_vp8(true)
            // Later sound would only wait for what was lost.
            .set_reordering_size_audio(5)
            .set_reordering_timeout_audio(Some(Duration::from_millis(80)))
            .enable_bwe(Some(Bitrate::from(u64::from(FIRST_RATE))))
            .set_stats_interval(Some(Duration::from_secs(1)))
            .set_sctp_max_buffered_amount(MOST_WAITING);
        Self {
            state: Arc::new(Mutex::new(State {
                rtc: config.build(now),
                offer: None,
                remote_offer: None,
                answer: None,
                remote_lines: vec![],
                early: vec![],
                channels: vec![],
                unused: 0,
                longest: 0,
                has_messages: false,
                are_messages_refused: false,
                events: VecDeque::new(),
                next: now,
                wake: None,
                to_network: None,
                addresses: vec![],
                search: Search::default(),
                connection: Connection::New,
                searching: None,
                parts: HashMap::new(),
                rate: FIRST_RATE,
                is_encrypted: false,
                numbers: None,
                is_closed: false,
            })),
        }
    }
}

/// Does something with the state, and sends what comes out of it.
fn change<T>(state: &Mutex<State>, action: impl FnOnce(&mut State) -> T) -> T {
    let mut state = lock(state);
    let result = action(&mut state);
    state.drain();
    if let Some(wake) = &state.wake {
        let _ = wake.send(FromNetwork::Wake);
    }
    result
}

impl Call {
    fn change<T>(&self, action: impl FnOnce(&mut State) -> T) -> T {
        change(&self.state, action)
    }

    /// Opens the way to the network. `open` asks the browser process for it, and `tell` hears what
    /// happens, until the call is over. The servers can tell how others see this side.
    pub fn start(
        &self,
        servers: &[String],
        open: impl FnOnce(GenericSender<FromNetwork>),
        tell: impl FnMut(Event) + Send + 'static,
    ) {
        if lock(&self.state).wake.is_some() {
            return;
        }
        let Some((sender, receiver)) = generic_channel::channel() else {
            return;
        };
        lock(&self.state).search = Search::new(servers);
        let state = self.state.clone();
        let run = move || run(&state, &receiver, tell);
        if thread::Builder::new().spawn(run).is_ok() {
            lock(&self.state).wake = Some(sender.clone());
            open(sender);
        }
    }

    pub fn close(&self) {
        self.change(|state| {
            state.is_closed = true;
            state.end_parts();
            if let Err(error) = state.rtc.close() {
                debug!("A call didn't end well: {error}");
            }
        });
        lock(&self.state).to_network = None;
    }

    pub fn numbers(&self) -> Numbers {
        let state = lock(&self.state);
        let parts = || state.parts.values();
        let sent = |part: &Part| {
            let sender = part.sender.as_ref()?;
            Some((part.sent.clone()?, sender.count(), sender.rate()))
        };
        let received = |part: &Part| Some((part.received.clone()?, part.ear.as_ref()?.count()));
        Numbers {
            all: state.numbers.clone(),
            sent: parts().filter_map(sent).collect(),
            received: parts().filter_map(received).collect(),
        }
    }

    pub fn create_offer(&self, wishes: &mut [Wish], is_restart: bool) -> Result<String, Trouble> {
        self.change(|state| state.create_offer(wishes, is_restart))
    }

    pub fn create_answer(&self, wishes: &[Wish]) -> Result<String, Trouble> {
        self.change(|state| state.create_answer(wishes))
    }

    /// The answer is on its way.
    pub fn answered(&self) {
        lock(&self.state).answer = None;
    }

    /// The offer is given up, for example because the other side has sent one at the same time.
    pub fn forget_offer(&self) {
        self.change(|state| {
            state.offer = None;
            state.remote_offer = None;
            state.answer = None;
        });
    }

    /// Returns what the other side wants to do.
    pub fn take_offer(&self, text: &str) -> Result<Vec<Line>, Trouble> {
        self.change(|state| state.take_offer(text))
    }

    pub fn take_answer(&self, text: &str) -> Result<Vec<Line>, Trouble> {
        self.change(|state| state.take_answer(text))
    }

    /// From now on, this goes through its parts, and nothing else.
    pub fn let_flow(&self, flows: Vec<Flow>) {
        let weak = Arc::downgrade(&self.state);
        self.change(|state| {
            let mut old = std::mem::take(&mut state.parts);
            for flow in flows {
                let mid = Mid::from(&*flow.mid);
                let mut part = old.remove(&mid).unwrap_or_default();
                part.sender = flow.sends.map(|sending| match part.sender.take() {
                    Some(mut sender) => {
                        sender.change(&sending);
                        sender
                    }
                    None => {
                        let weak = weak.clone();
                        Sender::new(&sending, state.is_encrypted, move |time, data| {
                            if let Some(state) = weak.upgrade() {
                                change(&state, |state| state.write(mid, time, data));
                            }
                        })
                    }
                });
                part.ear = flow.receives.map(|source| {
                    let old = part.ear.take().filter(|ear| ear.is_for(&source));
                    old.unwrap_or_else(|| {
                        let weak = weak.clone();
                        Ear::new(&source, move || {
                            if let Some(state) = weak.upgrade() {
                                change(&state, |state| state.ask(mid));
                            }
                        })
                    })
                });
                state.parts.insert(mid, part);
            }
            state.share();
        });
    }

    /// An address of the other side.
    pub fn add_candidate(&self, text: &str) -> Result<(), Trouble> {
        self.change(|state| state.add_candidate(text))
    }

    /// Returns its number. It opens once both sides have agreed on it. None if the page has chosen an
    /// id that isn't free.
    pub fn add_channel(&self, config: ChannelConfig) -> Option<usize> {
        self.change(|state| {
            if config.negotiated.is_some_and(|id| !state.is_free(id)) {
                return None;
            }
            state.channels.push(Channel {
                config,
                id: None,
                is_open: false,
                is_closed: false,
            });
            state.open_channels();
            Some(state.channels.len() - 1)
        })
    }

    /// How many bytes the other side takes in one message.
    pub fn longest_message(&self) -> usize {
        lock(&self.state).longest
    }

    /// Whether something has to be agreed on before messages can be sent.
    pub fn wants_messages(&self) -> bool {
        let state = lock(&self.state);
        !state.has_messages && state.channels.iter().any(|channel| !channel.is_closed)
    }

    /// Returns false if there is no room for it.
    pub fn send(&self, channel: usize, is_text: bool, data: &[u8]) -> bool {
        // str0m 0.26 only counts it, and the other side would wait for it instead of taking the next one.
        if data.is_empty() {
            warn!("An empty message of a call wasn't sent");
            return true;
        }
        self.change(|state| {
            let Some(mut channel) = state.channel(channel) else {
                return true;
            };
            channel.write(!is_text, data).unwrap_or_else(|error| {
                warn!("A message of a call wasn't sent: {error}");
                true
            })
        })
    }

    /// How many bytes still wait to be sent.
    pub fn waiting(&self, channel: usize) -> usize {
        let mut state = lock(&self.state);
        state
            .channel(channel)
            .map_or(0, |mut it| it.buffered_amount())
    }

    /// The page wants to hear when no more than that wait.
    pub fn set_low(&self, channel: usize, low: usize) {
        self.change(|state| {
            if let Some(mut channel) = state.channel(channel) {
                channel.set_buffered_amount_low_threshold(low);
            }
        });
    }

    pub fn close_channel(&self, number: usize) {
        self.change(|state| {
            let Some(channel) = state.channels.get_mut(number) else {
                return;
            };
            match channel.id {
                Some(id) if channel.is_open => state.rtc.direct_api().close_data_channel(id),
                _ if !channel.is_closed => {
                    channel.is_closed = true;
                    state.events.push_back(Event::ChannelClosed(number));
                }
                _ => {}
            }
        });
    }
}

/// Looks after one call until it's over.
fn run(state: &Mutex<State>, inbox: &GenericReceiver<FromNetwork>, mut tell: impl FnMut(Event)) {
    let mut taken = 0;
    loop {
        let (next, events) = {
            let mut state = lock(state);
            let events = std::mem::take(&mut state.events);
            if state.is_closed {
                return;
            }
            (state.next, events)
        };
        events.into_iter().for_each(&mut tell);
        let wait = next.saturating_duration_since(Instant::now());
        let message = if wait.is_zero() {
            inbox.try_recv()
        } else {
            inbox.try_recv_timeout(wait)
        };
        let mut state = lock(state);
        match message {
            Ok(FromNetwork::Data { from, data }) => {
                state.hear(from, &data);
                taken += 1;
                if taken == 50 {
                    state.to_network(ToNetwork::Taken(std::mem::take(&mut taken)));
                }
            }
            Ok(FromNetwork::Open { sender, addresses }) => state.open(sender, addresses),
            Ok(FromNetwork::Found { addresses, .. }) => state.search.found(&addresses),
            Ok(FromNetwork::Wake) => {}
            Err(TryReceiveError::Empty) => {}
            Ok(FromNetwork::Closed) | Err(_) => {
                state.leave();
                let events = std::mem::take(&mut state.events);
                drop(state);
                return events.into_iter().for_each(tell);
            }
        }
        state.search();
        if state.next <= Instant::now() {
            state.look();
        }
    }
}

fn media_kind(is_sound: bool) -> MediaKind {
    if is_sound {
        MediaKind::Audio
    } else {
        MediaKind::Video
    }
}

impl State {
    fn to_network(&self, message: ToNetwork) {
        if let Some(network) = &self.to_network {
            let _ = network.send(message);
        }
    }

    /// Takes out what has to be sent and what has happened. str0m wants this after each change.
    fn drain(&mut self) {
        let mut is_settled = false;
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Transmit(data)) => {
                    // The same could also leave from another address that it has.
                    if self.own_address(data.destination) == Some(data.source) {
                        self.to_network(ToNetwork::Send {
                            to: data.destination,
                            data: data.contents.to_vec(),
                        });
                    }
                }
                Ok(Output::Event(event)) => self.take(event),
                Ok(Output::Timeout(next)) => {
                    let now = Instant::now();
                    let is_for_channels =
                        next <= now && self.rtc.last_timeout_reason() == Reason::Channel;
                    if is_for_channels && !std::mem::replace(&mut is_settled, true) {
                        // New channels get their ids this way, before the page can choose the same.
                        if let Err(error) = self.rtc.handle_input(Input::Timeout(now)) {
                            debug!("A call can't go on right away: {error}");
                        }
                        continue;
                    }
                    self.find_open_channels();
                    // If no id is free, str0m would try it again and again.
                    let soon = now + Duration::from_millis(10);
                    let next = if is_for_channels { soon } else { next };
                    // It can also be far in the future.
                    let next = next.min(now + Duration::from_secs(1));
                    self.next = self.search.next().map_or(next, |it| it.min(next));
                    return;
                }
                Err(error) => {
                    warn!("A call has failed: {error}");
                    return self.leave();
                }
            }
        }
    }

    /// Nothing more comes.
    fn leave(&mut self) {
        self.rtc.disconnect();
        self.next = Instant::now() + Duration::from_secs(1);
        self.end_parts();
        self.end_channels();
        self.events.push_back(Event::Candidate(None));
        self.connect(Connection::Failed);
        self.events.push_back(Event::Left);
    }

    /// Nothing gets encoded any more that nobody would hear.
    fn end_parts(&mut self) {
        self.is_encrypted = false;
        self.parts.clear();
    }

    fn end_channels(&mut self) {
        for (number, channel) in self.channels.iter_mut().enumerate() {
            if !std::mem::replace(&mut channel.is_closed, true) {
                self.events.push_back(Event::ChannelClosed(number));
            }
        }
    }

    fn connect(&mut self, connection: Connection) {
        self.searching = matches!(connection, Connection::Checking | Connection::Disconnected)
            .then(|| self.searching.unwrap_or_else(Instant::now));
        if std::mem::replace(&mut self.connection, connection) != connection {
            self.events.push_back(Event::Connection(connection));
        }
    }

    fn number(&self, id: ChannelId) -> Option<usize> {
        self.channels.iter().position(|it| it.id == Some(id))
    }

    /// Whether the page can choose this id for a channel.
    fn is_free(&mut self, id: u16) -> bool {
        // str0m knows one that the page has closed until the other side has heard of it.
        let is_used =
            |it: &Channel| it.config.negotiated == Some(id) && (!it.is_closed || it.id.is_some());
        id < FIRST_UNUSED
            && !self.channels.iter().any(is_used)
            && (self.rtc.direct_api().channel_id_by_sctp_stream_id(id)).is_none()
    }

    fn opened(&mut self, number: usize, id: ChannelId, stream: u16) {
        let channel = &mut self.channels[number];
        channel.is_open = true;
        if channel.is_closed {
            return self.rtc.direct_api().close_data_channel(id);
        }
        self.events.push_back(Event::ChannelOpen(number, stream));
    }

    /// str0m doesn't say so if the other side has already sent something over one that the page then
    /// makes with the same id.
    fn find_open_channels(&mut self) {
        for number in 0..self.channels.len() {
            let channel = &self.channels[number];
            if let (Some(stream), Some(id), false) =
                (channel.config.negotiated, channel.id, channel.is_open)
                && self.rtc.channel(id).is_some()
            {
                self.opened(number, id, stream);
            }
        }
    }

    fn channel(&mut self, number: usize) -> Option<str0m::channel::Channel<'_>> {
        let channel = self.channels.get(number).filter(|it| !it.is_closed)?;
        self.rtc.channel(channel.id?)
    }

    fn take(&mut self, event: RtcEvent) {
        match event {
            RtcEvent::IceConnectionStateChange(state) => self.connect(match state {
                IceConnectionState::New => Connection::New,
                IceConnectionState::Checking => Connection::Checking,
                IceConnectionState::Connected | IceConnectionState::Completed => {
                    Connection::Connected
                }
                IceConnectionState::Disconnected => Connection::Disconnected,
            }),
            RtcEvent::Connected => {
                self.is_encrypted = true;
                for sender in self.senders() {
                    sender.open();
                }
                self.events.push_back(Event::Encrypted);
                self.open_channels();
            }
            RtcEvent::MediaData(data) => {
                let part = self.parts.get_mut(&data.mid);
                let Some(ear) = part.and_then(|part| part.ear.as_mut()) else {
                    return;
                };
                ear.push(&data);
                if !std::mem::replace(&mut ear.has_begun, true) {
                    self.events.push_back(Event::Flows(data.mid.to_string()));
                }
            }
            RtcEvent::KeyframeRequest(request) => {
                let part = self.parts.get(&request.mid);
                if let Some(sender) = part.and_then(|part| part.sender.as_ref()) {
                    sender.complete();
                }
            }
            RtcEvent::PeerStats(numbers) => self.numbers = Some(numbers),
            RtcEvent::MediaEgressStats(numbers) => {
                if let Some(part) = self.parts.get_mut(&numbers.mid) {
                    part.sent = Some(numbers);
                }
            }
            RtcEvent::MediaIngressStats(numbers) => {
                if let Some(part) = self.parts.get_mut(&numbers.mid) {
                    part.received = Some(numbers);
                }
            }
            RtcEvent::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.rate = estimate.as_u64().try_into().unwrap_or(u32::MAX);
                self.share();
            }
            RtcEvent::ChannelOpen(id, label) => {
                let stream = self.rtc.direct_api().sctp_stream_id_by_channel_id(id);
                let stream = stream.unwrap_or_default();
                if stream >= FIRST_UNUSED {
                    return;
                }
                if let Some(number) = self.number(id) {
                    return self.opened(number, id, stream);
                }
                let config = self.rtc.channel(id).and_then(|it| it.config().cloned());
                let config = config.unwrap_or(ChannelConfig {
                    label,
                    ..ChannelConfig::default()
                });
                self.channels.push(Channel {
                    config: config.clone(),
                    id: Some(id),
                    is_open: true,
                    is_closed: false,
                });
                let number = self.channels.len() - 1;
                (self.events).push_back(Event::NewChannel(number, config, stream));
            }
            RtcEvent::ChannelData(data) => {
                if let Some(channel) = self.number(data.id) {
                    self.events.push_back(Event::Message {
                        channel,
                        is_text: !data.binary,
                        data: data.data,
                    });
                }
            }
            RtcEvent::ChannelBufferedAmountLow(id) => {
                let number = self.number(id);
                self.events.extend(number.map(Event::ChannelLow));
            }
            RtcEvent::ChannelClose(id) => {
                if let Some(number) = self.number(id) {
                    let channel = &mut self.channels[number];
                    channel.id = None;
                    if !std::mem::replace(&mut channel.is_closed, true) {
                        self.events.push_back(Event::ChannelClosed(number));
                    }
                }
            }
            RtcEvent::Closed => self.leave(),
            _ => {}
        }
    }

    fn senders(&self) -> impl Iterator<Item = &Sender> {
        self.parts.values().filter_map(|part| part.sender.as_ref())
    }

    fn share(&mut self) {
        let wanted = share(self.senders(), self.rate);
        let wanted = Bitrate::from(u64::from(wanted));
        self.rtc.bwe().set_bitrate(Bitrate::ZERO, wanted);
    }

    fn write(&mut self, mid: Mid, time: MediaTime, data: Vec<u8>) {
        let Some(writer) = self.rtc.writer(mid) else {
            return;
        };
        let is_known = |codec| matches!(codec, Codec::Opus | Codec::Vp8);
        let mut kinds = writer.payload_params();
        let Some(kind) = kinds.find(|it| is_known(it.spec().codec)).map(|it| it.pt()) else {
            return;
        };
        drop(kinds);
        if let Err(error) = writer.write(kind, Instant::now(), time, data) {
            debug!("A piece of a track wasn't sent: {error}");
        }
    }

    /// Asks the other side for a complete picture.
    fn ask(&mut self, mid: Mid) {
        let Some(mut writer) = self.rtc.writer(mid) else {
            return;
        };
        if let Err(error) = writer.request_keyframe(None, KeyframeRequestKind::Pli) {
            debug!("The other side can't be asked for a picture: {error}");
        }
    }

    fn input(&mut self, input: Input<'_>) {
        if let Err(error) = self.rtc.handle_input(input) {
            // Anybody can send something that makes no sense.
            debug!("A call got something wrong: {error}");
        }
        self.drain();
    }

    fn look(&mut self) {
        self.input(Input::Timeout(Instant::now()));
        if (self.searching).is_some_and(|since| since.elapsed() > PATIENCE) {
            self.connect(Connection::Failed);
        }
    }

    fn hear(&mut self, from: SocketAddr, data: &[u8]) {
        if let Some(seen) = self.search.hear(from, data) {
            return seen.into_iter().for_each(|seen| self.add_seen(seen));
        }
        let Some(to) = self.own_address(from) else {
            return;
        };
        if let Ok(received) = Receive::new(Protocol::Udp, from, to, data) {
            self.input(Input::Receive(Instant::now(), received));
        }
    }

    /// The one of this side that somebody reaches.
    fn own_address(&self, other: SocketAddr) -> Option<SocketAddr> {
        let is_known = is_made_up(other.ip());
        let own = self
            .addresses
            .iter()
            .filter(|own| own.is_ipv4() == other.is_ipv4());
        // Without a permission there is only the one that is made up, and it stands for both.
        own.max_by_key(|own| is_made_up(own.ip()) == is_known)
            .copied()
    }

    /// Others see this side there.
    fn add_seen(&mut self, seen: SocketAddr) {
        let own = self.own_address(seen).unwrap_or_else(|| {
            // Nobody has to know this either.
            let own = SocketAddr::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(), 9);
            self.addresses.push(own);
            own
        });
        match Candidate::server_reflexive(seen, own, "udp") {
            Ok(candidate) if seen != own => self.tell_candidate(candidate),
            _ => {}
        }
        self.drain();
    }

    /// Goes on with the search for how others see this side.
    fn search(&mut self) {
        let now = Instant::now();
        for (to, data) in self.search.ask(now) {
            self.to_network(ToNetwork::Send { to, data });
        }
        if self.search.is_over(now) {
            self.events.push_back(Event::Candidate(None));
        }
        if let Some(next) = self.search.next() {
            self.next = self.next.min(next);
        }
    }

    fn open(&mut self, sender: GenericSender<ToNetwork>, addresses: Vec<SocketAddr>) {
        self.to_network = Some(sender);
        self.addresses = addresses;
        for address in self.addresses.clone() {
            if let Ok(candidate) = Candidate::host(address, "udp") {
                self.tell_candidate(candidate);
            }
        }
        for (host, port) in self.search.begin() {
            self.to_network(ToNetwork::Find { host, port });
        }
        self.drain();
    }

    fn tell_candidate(&mut self, candidate: Candidate) {
        if let Some(candidate) = self.rtc.add_local_candidate(candidate) {
            let text = with_name(&candidate.to_sdp_string(), candidate.addr().ip());
            self.events.push_back(Event::Candidate(Some(text)));
        }
    }

    /// Gives those channels that the page has made so far to the other side.
    fn open_channels(&mut self) {
        if !self.has_messages {
            return;
        }
        // Those with an id first, or the others could get it.
        let mut channels: Vec<_> = self.channels.iter_mut().enumerate().collect();
        channels.sort_by_key(|(_, channel)| channel.config.negotiated.is_none());
        for (number, channel) in channels {
            // The others get a free id, which is only certain once both sides have their roles.
            let is_ready = self.is_encrypted || channel.config.negotiated.is_some();
            if channel.id.is_none() && !channel.is_closed && is_ready {
                // The other side can take the one that the page has chosen before both have agreed.
                let chosen = channel.config.negotiated;
                let mut api = self.rtc.direct_api();
                if chosen.is_some_and(|id| api.channel_id_by_sctp_stream_id(id).is_some()) {
                    channel.is_closed = true;
                    self.events.push_back(Event::ChannelClosed(number));
                    continue;
                }
                // Not through the changes for the other side, or an offer that waits for its answer
                // would be too old.
                channel.id = Some(api.create_data_channel(channel.config.clone()));
            }
        }
    }

    fn create_offer(&mut self, wishes: &mut [Wish], is_restart: bool) -> Result<String, Trouble> {
        if self.remote_offer.is_some() || self.answer.is_some() {
            return Err(Trouble::Order("The other side waits for an answer"));
        }
        let offers_messages = !self.has_messages && self.channels.iter().any(|it| !it.is_closed);
        let mut unused = None;
        if offers_messages {
            let api = self.rtc.direct_api();
            // The other side can have taken some.
            unused = (FIRST_UNUSED + self.unused..u16::MAX)
                .find(|id| api.channel_id_by_sctp_stream_id(*id).is_none());
            let Some(id) = unused else {
                return Err(Trouble::Order("There were too many offers"));
            };
            self.unused = id + 1 - FIRST_UNUSED;
        }
        let mut changes = self.rtc.sdp_api();
        for wish in wishes.iter_mut() {
            match &wish.mid {
                Some(mid) if wish.is_stopped => changes.stop_media(Mid::from(&**mid)),
                Some(mid) => changes.set_direction(Mid::from(&**mid), wish.direction),
                None if wish.is_stopped => {}
                None => {
                    let mid = changes.add_media(
                        media_kind(wish.is_sound),
                        wish.direction,
                        Some(wish.streams.first().cloned().unwrap_or_else(|| "-".into())),
                        Some(wish.track.clone()),
                        None,
                    );
                    wish.mid = Some(mid.to_string());
                }
            }
        }
        if unused.is_some() {
            changes.add_channel_with_config(ChannelConfig {
                negotiated: unused,
                ..ChannelConfig::default()
            });
        }
        if is_restart || !changes.has_changes() || (self.are_messages_refused && offers_messages) {
            // str0m only makes an offer if it has something new, and messages that were offered once
            // aren't new to it.
            changes.ice_restart(true);
        }
        let Some((offer, pending)) = changes.apply() else {
            return Err(Trouble::Order("There is nothing to offer"));
        };
        let text = sdp::change(&offer.to_sdp_string(), |line| fulfil(line, wishes, None));
        let text = with_names(&text);
        self.offer = Some((text.clone(), pending));
        Ok(text)
    }

    fn take_offer(&mut self, text: &str) -> Result<Vec<Line>, Trouble> {
        let text = without_names(text);
        let offer = SdpOffer::from_sdp_string(&text);
        let offer = offer.map_err(|error| Trouble::Content(error.to_string()))?;
        self.offer = None;
        self.answer = None;
        self.remote_offer = Some(offer);
        self.remote_lines = sdp::lines(&text);
        self.longest = sdp::longest_message(&text);
        Ok(self.remote_lines.clone())
    }

    fn create_answer(&mut self, wishes: &[Wish]) -> Result<String, Trouble> {
        if let Some(offer) = self.remote_offer.take() {
            let answer = self.rtc.sdp_api().accept_offer(offer)?;
            self.answer = Some(answer.to_sdp_string());
            self.agreed();
        }
        let Some(answer) = self.answer.clone() else {
            return Err(Trouble::Order("There is no offer"));
        };
        let lines = self.remote_lines.clone();
        let text = sdp::change(&answer, |line| fulfil(line, wishes, Some(&lines)));
        for line in sdp::lines(&text) {
            if matches!(line.kind, Kind::Sound | Kind::Pictures) {
                let mut changes = self.rtc.sdp_api();
                changes.set_direction(Mid::from(&*line.mid), line.direction);
            }
        }
        Ok(with_names(&text))
    }

    fn take_answer(&mut self, text: &str) -> Result<Vec<Line>, Trouble> {
        let text = without_names(text);
        let answer = SdpAnswer::from_sdp_string(&text);
        let answer = answer.map_err(|error| Trouble::Content(error.to_string()))?;
        let Some((_, pending)) = self.offer.take() else {
            return Err(Trouble::Order("Nothing was offered"));
        };
        self.rtc.sdp_api().accept_answer(pending, answer)?;
        self.remote_lines = sdp::lines(&text);
        self.longest = sdp::longest_message(&text);
        self.agreed();
        Ok(self.remote_lines.clone())
    }

    fn agreed(&mut self) {
        let mut lines = self.remote_lines.iter();
        let messages = lines.find(|line| line.kind == Kind::Messages);
        match messages.map(|line| line.is_rejected) {
            Some(false) => self.has_messages = true,
            // The page would offer them again and again.
            Some(true) if !self.has_messages => {
                self.are_messages_refused = true;
                self.end_channels();
            }
            _ => {}
        }
        for candidate in std::mem::take(&mut self.early) {
            self.rtc.add_remote_candidate(candidate);
        }
        self.open_channels();
    }

    fn add_candidate(&mut self, text: &str) -> Result<(), Trouble> {
        let text = without_names(text.trim().trim_start_matches("a="));
        if text.is_empty() {
            return Ok(());
        }
        // Names that nobody here knows, and ways that go over TCP.
        let mut words = text.split_whitespace().skip(2);
        let is_udp = words
            .next()
            .is_some_and(|it| it.eq_ignore_ascii_case("udp"));
        if !is_udp || words.nth(1).is_none_or(|it| it.parse::<IpAddr>().is_err()) {
            return Ok(());
        }
        let candidate = Candidate::from_sdp_string(&text);
        let candidate = candidate.map_err(|error| Trouble::Content(error.to_string()))?;
        if self.remote_offer.is_some() {
            self.early.push(candidate);
        } else {
            self.rtc.add_remote_candidate(candidate);
        }
        Ok(())
    }
}

/// What a line of an offer says, or of an answer to `offered`.
fn fulfil(line: &Line, wishes: &[Wish], offered: Option<&[Line]>) -> Option<Line> {
    let wish = wishes
        .iter()
        .find(|it| it.mid.as_ref().is_some_and(|mid| line.is(mid)));
    if !matches!(line.kind, Kind::Sound | Kind::Pictures) {
        return None;
    }
    let mut new = line.clone();
    let wanted = wish.map_or(Direction::Inactive, |wish| wish.direction);
    new.direction = match offered {
        Some(lines) => {
            let offered = lines.iter().find(|it| it.is(&line.mid));
            let possible = offered.map_or(Direction::Inactive, |it| it.direction.invert());
            sdp::both(wanted, possible)
        }
        None => wanted,
    };
    if let Some(wish) = wish {
        new.streams = wish.streams.clone();
        new.track = Some(wish.track.clone());
    }
    Some(new)
}

/// Pages see a name in place of an address that only this browser knows, as in other browsers.
fn name(address: Ipv4Addr) -> String {
    let number = u32::from(address);
    format!("{number:08x}-0000-4000-8000-{number:012x}.local")
}

fn address(name: &str) -> Option<Ipv4Addr> {
    let number = u32::from_str_radix(name.get(..8)?, 16).ok()?;
    Some(Ipv4Addr::from(number)).filter(|it| self::name(*it) == name)
}

fn with_name(text: &str, address: IpAddr) -> String {
    match address {
        IpAddr::V4(v4) if is_made_up(address) => text.replace(&v4.to_string(), &name(v4)),
        _ => text.to_owned(),
    }
}

/// Does something with each line that has an address in it.
fn for_candidates(text: &str, change: impl Fn(&str) -> Option<String>) -> String {
    let lines = text.split_inclusive('\n').map(|line| {
        if !line.trim_start_matches("a=").starts_with("candidate:") {
            return line.to_owned();
        }
        let words = line.split(' ');
        let words: Vec<_> = words
            .map(|it| change(it).unwrap_or_else(|| it.to_owned()))
            .collect();
        words.join(" ")
    });
    lines.collect()
}

fn with_names(text: &str) -> String {
    for_candidates(text, |word| {
        let address: Ipv4Addr = word.parse().ok()?;
        is_made_up(address.into()).then(|| name(address))
    })
}

fn without_names(text: &str) -> String {
    for_candidates(text, |word| Some(address(word)?.to_string()))
}
