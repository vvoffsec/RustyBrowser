//! The way out for the calls of a page. This runs in the browser process, which owns the sockets and
//! decides where a page's process can send something. It takes that process as a hostile one.
//!
//! - Nothing but small STUN messages goes to an address before the one who listens there has agreed: it
//!   has to answer a request as the other side of a call does, and again at least every 30 seconds.
//! - A page that can't use the camera or the microphone never learns the address of this computer in
//!   its own network, and reaches nothing there. If there is a proxy, it reaches nothing at all, because
//!   calls would go past it and show where the person is. Once the person says no, only those who have
//!   agreed before can still be reached.
//! - No page reaches this computer itself.
//! - Two pages of the same website always find each other, with addresses that only the browser knows.
//!   What they send stays in this process. Pages of different websites can't tell that way that they
//!   are open in the same browser, unless both may use the camera or the microphone.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use log::warn;
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
pub use servo_constellation_traits::calls::{FromNetwork, ToNetwork};

/// Longer ones would be split on their way.
const LONGEST: usize = 2000;
/// A name in a STUN message has up to 513 bytes, and the rest needs much less.
const LONGEST_STUN: usize = 800;
/// Many home routers look into what goes to these, and open ways into the network for it.
const REFUSED_PORTS: [u16; 8] = [69, 137, 161, 1719, 1720, 5060, 5061, 10080];
/// How many pieces can wait for a page. More are lost, as on any way that is too slow.
const MOST_WAITING: usize = 2000;
/// How many requests all calls of a website can send each second to those who haven't agreed.
const MOST_REQUESTS: u32 = 200;
/// How many requests can wait for an answer, and how many addresses can have agreed.
const MOST_ASKED: usize = 2000;
const MOST_AGREED: usize = 500;
/// For a website, and for all together. Calls that have just ended still count for a moment, and each
/// one looks for the addresses of a few servers.
const MOST_CALLS: [usize; 2] = [64, 200];
const MOST_SEARCHES: [usize; 2] = [128, 256];
/// <https://www.rfc-editor.org/rfc/rfc7675#section-5.1>
const AGREED: Duration = Duration::from_secs(30);
/// The number of WSAENETRESET on Windows.
const NET_RESET: i32 = 10052;
/// How often it looks at least whether the page is still there.
const PATIENCE: Duration = Duration::from_secs(1);

/// The calls of this browser, with the addresses that pages see.
static OWN: Mutex<Vec<(SocketAddr, Weak<Shared>)>> = Mutex::new(vec![]);
/// The websites that look for an address, once for each search.
static SEARCHES: Mutex<Vec<String>> = Mutex::new(vec![]);
/// For each website, when its last second has begun, and how many requests there were in it.
static REQUESTS: Mutex<Option<HashMap<String, (Instant, u32)>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether this website may ask somebody now who hasn't agreed.
fn may_ask(site: &str) -> bool {
    let now = Instant::now();
    let mut requests = lock(&REQUESTS);
    let requests = requests.get_or_insert_default();
    requests.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(1));
    let (_, count) = requests.entry(site.to_owned()).or_insert((now, 0));
    *count += 1;
    *count <= MOST_REQUESTS
}

/// Whether there can be one more for this website.
fn has_room<'a>(all: impl Iterator<Item = &'a str>, site: &str, most: [usize; 2]) -> bool {
    let (mut own, mut count) = (0, 0);
    for it in all {
        own += usize::from(it == site);
        count += 1;
    }
    own < most[0] && count < most[1]
}

/// The search of a website for an address, until it's dropped.
struct Search(String);

impl Search {
    fn begin(site: &str) -> Option<Self> {
        let mut searches = lock(&SEARCHES);
        if !has_room(searches.iter().map(String::as_str), site, MOST_SEARCHES) {
            return None;
        }
        searches.push(site.to_owned());
        Some(Self(site.to_owned()))
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        let mut searches = lock(&SEARCHES);
        if let Some(at) = searches.iter().position(|site| *site == self.0) {
            searches.swap_remove(at);
        }
    }
}

/// Nobody in the world uses the addresses from 240.0.0.0 on.
pub fn is_made_up(address: IpAddr) -> bool {
    matches!(address, IpAddr::V4(address) if address.octets()[0] >= 240 && !address.is_broadcast())
}

fn make_up() -> Option<SocketAddr> {
    let mut bytes = [0; 6];
    getrandom::fill(&mut bytes).ok()?;
    let [first, second, third, fourth, high, low] = bytes;
    let address = Ipv4Addr::new(first | 0xf0, second, third, fourth);
    let port = u16::from_be_bytes([high, low]).max(1024);
    (!address.is_broadcast()).then(|| (address, port).into())
}

/// Anybody can have such an address in their own network.
fn is_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [first, second, ..] = address.octets();
            address.is_private() || (first == 100 && second & 0xc0 == 64)
        }
        IpAddr::V6(address) => address.is_unique_local(),
    }
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [first, second, third, _] = address.octets();
            let is_special = matches!(
                (first, second, third),
                (0 | 127 | 224.., ..)
                    | (169, 254, _)
                    | (192, 0, 0 | 2)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            );
            !is_special && !is_local(address.into())
        }
        // All that are given out so far begin like this, without those for examples and for older
        // ways that lead to addresses of version 4.
        IpAddr::V6(address) => {
            let [first, second, ..] = address.segments();
            let is_special = matches!(
                (first, second),
                (0x2002 | 0x3ff0..=0x3fff, _) | (0x2001, ..0x200 | 0xdb8)
            );
            first & 0xe000 == 0x2000 && !is_special
        }
    }
}

/// Whether it's this computer, or may be in the person's own network although it's public, as all
/// addresses of version 6 are. Providers often give a customer all with the same first 56 bits. This
/// sends nothing.
fn is_near(address: IpAddr, may_be_local: bool) -> bool {
    // Only an own address can be used for a socket.
    if !UdpSocket::bind((address, 0))
        .is_err_and(|error| error.kind() == ErrorKind::AddrNotAvailable)
    {
        return true;
    }
    let IpAddr::V6(address) = address else {
        return false;
    };
    if may_be_local {
        return false;
    }
    let own = main_address("[::]:0", (address, 9).into());
    matches!(own, Some(IpAddr::V6(own)) if own.octets()[..7] == address.octets()[..7])
}

/// A piece of STUN with its number.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stun {
    Request([u8; 12]),
    Answer {
        number: [u8; 12],
        /// It says yes, and is signed as only the other side of a call does it.
        agrees: bool,
    },
}

/// Only what calls need: questions for a way and the answers to them, with the parts that belong there.
/// <https://www.rfc-editor.org/rfc/rfc8489#section-5>
fn stun(data: &[u8], is_from_page: bool) -> Option<Stun> {
    const SIGNATURES: [u16; 2] = [0x8, 0x1c];
    /// Names, addresses, errors, and what ICE says about a way.
    const PARTS: [u16; 15] = [
        0x1, 0x6, 0x9, 0xa, 0x20, 0x22, 0x24, 0x25, 0x8022, 0x8028, 0x8029, 0x802a, 0xc057, 0x8,
        0x1c,
    ];
    let (head, mut rest) = data.split_at_checked(20)?;
    let pair = |at: &[u8]| u16::from_be_bytes([at[0], at[1]]);
    let is_right =
        head[4..8] == [0x21, 0x12, 0xa4, 0x42] && usize::from(pair(&head[2..])) == rest.len();
    if !is_right || data.len() > LONGEST_STUN {
        return None;
    }
    let mut is_signed = false;
    while !rest.is_empty() {
        let (start, after) = rest.split_at_checked(4)?;
        let (kind, length) = (pair(start), usize::from(pair(&start[2..])));
        // Nobody has to understand the kinds from here on.
        if !PARTS.contains(&kind) && (is_from_page || kind < 0x8000) {
            return None;
        }
        is_signed |= SIGNATURES.contains(&kind);
        rest = after.split_at_checked(length.next_multiple_of(4))?.1;
    }
    let number = head[8..].try_into().ok()?;
    match pair(head) {
        0x1 => Some(Stun::Request(number)),
        kind @ (0x101 | 0x111) => Some(Stun::Answer {
            number,
            agrees: kind == 0x101 && is_signed,
        }),
        _ => None,
    }
}

/// Who may get what.
struct Ways {
    /// Whether the person lets the page see or hear them now.
    is_trusted: bool,
    has_proxy: bool,
    /// The requests of the page and of the others that have no answer yet.
    asked: VecDeque<(SocketAddr, [u8; 12])>,
    heard: VecDeque<(SocketAddr, [u8; 12])>,
    /// Since when.
    agreed: HashMap<SocketAddr, Instant>,
}

fn note(list: &mut VecDeque<(SocketAddr, [u8; 12])>, address: SocketAddr, number: [u8; 12]) {
    if list.len() == MOST_ASKED {
        list.pop_front();
    }
    list.push_back((address, number));
}

/// Each one only has one answer.
fn take(
    list: &mut VecDeque<(SocketAddr, [u8; 12])>,
    address: SocketAddr,
    number: [u8; 12],
) -> bool {
    let at = list.iter().position(|it| *it == (address, number));
    at.and_then(|at| list.remove(at)).is_some()
}

impl Ways {
    fn new(is_trusted: bool, has_proxy: bool) -> Self {
        Self {
            is_trusted,
            has_proxy,
            asked: VecDeque::new(),
            heard: VecDeque::new(),
            agreed: HashMap::new(),
        }
    }

    /// Whether the page can reach somebody new.
    fn may_go_out(&self) -> bool {
        self.is_trusted || !self.has_proxy
    }

    /// Whether the page can reach it if it hasn't agreed yet.
    fn is_fit(&self, address: SocketAddr) -> bool {
        let ip = address.ip();
        self.may_go_out()
            && !REFUSED_PORTS.contains(&address.port())
            && (is_public(ip) || (self.is_trusted && is_local(ip)))
    }

    fn has_agreed(&self, address: SocketAddr, now: Instant) -> bool {
        { self.agreed.get(&address) }.is_some_and(|since| now.duration_since(*since) < AGREED)
    }

    /// `may_ask` is only called if that matters.
    fn may_send(
        &mut self,
        to: SocketAddr,
        data: &[u8],
        now: Instant,
        may_ask: impl FnOnce() -> bool,
    ) -> bool {
        if data.len() > LONGEST {
            return false;
        }
        let has_agreed = self.has_agreed(to, now);
        match stun(data, true) {
            Some(Stun::Request(number)) => {
                let may_send = has_agreed || may_ask();
                if may_send {
                    note(&mut self.asked, to, number);
                }
                may_send
            }
            // Who asks may have written somebody else's address on it.
            Some(Stun::Answer { number, .. }) => {
                let was_asked = take(&mut self.heard, to, number);
                has_agreed || (was_asked && may_ask())
            }
            None => has_agreed,
        }
    }

    fn may_hear(&mut self, from: SocketAddr, data: &[u8], now: Instant) -> bool {
        match stun(data, false) {
            Some(Stun::Request(number)) => {
                note(&mut self.heard, from, number);
                true
            }
            Some(Stun::Answer { number, agrees }) => {
                let is_wanted = take(&mut self.asked, from, number);
                if is_wanted && agrees {
                    self.agreed
                        .retain(|_, since| now.duration_since(*since) < AGREED);
                    if self.agreed.len() < MOST_AGREED {
                        self.agreed.insert(from, now);
                    }
                }
                is_wanted
            }
            None => self.has_agreed(from, now),
        }
    }
}

/// What the browser process knows about the page.
pub struct Caller {
    pub site: String,
    /// The person lets it see or hear them.
    pub is_trusted: bool,
    /// The person's other connections go through one.
    pub has_proxy: bool,
}

struct Shared {
    site: String,
    /// None if the page could not reach the network at the start.
    v4: Option<UdpSocket>,
    v6: Option<UdpSocket>,
    made_up: SocketAddr,
    ways: Mutex<Ways>,
    to_page: GenericSender<FromNetwork>,
    waiting: AtomicUsize,
    is_over: AtomicBool,
}

/// Dropping it closes the sockets.
pub struct Sockets(Arc<Shared>);

impl Drop for Sockets {
    fn drop(&mut self) {
        self.0.end();
    }
}

impl Sockets {
    pub fn is_over(&self) -> bool {
        self.0.is_over()
    }

    /// Whether the person lets the page see or hear them now.
    pub fn trust(&self, is_trusted: bool) {
        lock(&self.0.ways).is_trusted = is_trusted;
    }
}

/// The address that this computer uses for somebody, also if that is the one of a VPN. This sends nothing.
fn main_address(socket: &str, somebody: SocketAddr) -> Option<IpAddr> {
    let socket = UdpSocket::bind(socket).ok()?;
    socket.connect(somebody).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Opens the sockets for one call.
pub fn open(caller: Caller, to_page: GenericSender<FromNetwork>) -> Option<Sockets> {
    let (sender, from_page) = generic_channel::channel()?;
    let made_up = make_up()?;
    let mut addresses = vec![made_up];
    let (mut v4, mut v6) = (None, None);
    if caller.is_trusted || !caller.has_proxy {
        v4 = UdpSocket::bind("0.0.0.0:0").ok();
        v6 = UdpSocket::bind("[::]:0").ok();
    }
    for socket in [&v4, &v6].into_iter().flatten() {
        socket.set_read_timeout(Some(PATIENCE)).ok()?;
    }
    if caller.is_trusted {
        let ways = [
            (&v4, "0.0.0.0:0", "192.0.2.1:9"),
            (&v6, "[::]:0", "[2001:db8::1]:9"),
        ];
        addresses.extend(ways.into_iter().filter_map(|(socket, any, somebody)| {
            let port = socket.as_ref()?.local_addr().ok()?.port();
            let address = main_address(any, somebody.parse().ok()?)?;
            (is_public(address) || is_local(address)).then(|| SocketAddr::new(address, port))
        }));
    }
    let shared = Arc::new(Shared {
        site: caller.site,
        v4,
        v6,
        made_up,
        ways: Mutex::new(Ways::new(caller.is_trusted, caller.has_proxy)),
        to_page,
        waiting: AtomicUsize::new(0),
        is_over: AtomicBool::new(false),
    });
    {
        let mut own = lock(&OWN);
        own.retain(|(_, call)| call.strong_count() > 0);
        let calls: Vec<_> = own.iter().filter_map(|(_, call)| call.upgrade()).collect();
        if !has_room(calls.iter().map(|it| &*it.site), &shared.site, MOST_CALLS) {
            return None;
        }
        own.push((made_up, Arc::downgrade(&shared)));
    }
    let sockets = Sockets(shared.clone());
    let opened = FromNetwork::Open { sender, addresses };
    shared.to_page.send(opened).ok()?;
    for socket in [&shared.v4, &shared.v6].into_iter().flatten() {
        let (socket, shared) = (socket.try_clone().ok()?, shared.clone());
        spawn(move || shared.hear(&socket))?;
    }
    spawn(move || shared.obey(&from_page))?;
    Some(sockets)
}

fn spawn(action: impl FnOnce() + Send + 'static) -> Option<()> {
    thread::Builder::new().spawn(action).ok().map(|_| ())
}

impl Shared {
    fn end(&self) {
        if !self.is_over.swap(true, Ordering::Relaxed) {
            let _ = self.to_page.send(FromNetwork::Closed);
        }
    }

    fn is_over(&self) -> bool {
        self.is_over.load(Ordering::Relaxed)
    }

    /// Does what the page's process wants, until that is gone.
    fn obey(self: &Arc<Self>, from_page: &GenericReceiver<ToNetwork>) {
        while !self.is_over() {
            let message = from_page.try_recv_timeout(PATIENCE);
            // That can have changed while it waited.
            if self.is_over() {
                break;
            }
            match message {
                Ok(ToNetwork::Send { to, data }) => self.send(to, &data),
                Ok(ToNetwork::Find { host, port }) => self.find(host, port),
                Ok(ToNetwork::Taken(count)) => {
                    let waiting = self.waiting.load(Ordering::Relaxed);
                    (self.waiting).fetch_sub(count.min(waiting), Ordering::Relaxed);
                }
                Err(generic_channel::TryReceiveError::Empty) => {}
                Err(_) => break,
            }
        }
        self.end();
    }

    fn is_trusted(&self) -> bool {
        lock(&self.ways).is_trusted
    }

    /// Whether `is_allowed` and the page can reach it. Looking whether it's near comes last, as it
    /// costs the most.
    fn is_fit(&self, address: SocketAddr, is_allowed: impl FnOnce(&mut Ways) -> bool) -> bool {
        let mut ways = lock(&self.ways);
        let has_agreed = ways.has_agreed(address, Instant::now());
        let is_fit = (has_agreed || ways.is_fit(address)) && is_allowed(&mut ways);
        let is_trusted = ways.is_trusted;
        drop(ways);
        is_fit && (has_agreed || !is_near(address.ip(), is_trusted))
    }

    fn send(&self, to: SocketAddr, data: &[u8]) {
        // Without a part that says which network of this computer is meant.
        let to = SocketAddr::new(to.ip(), to.port());
        let may_send =
            |ways: &mut Ways| ways.may_send(to, data, Instant::now(), || may_ask(&self.site));
        if is_made_up(to.ip()) {
            let own = lock(&OWN).iter().find(|own| own.0 == to).cloned();
            let Some(other) = own.and_then(|(_, call)| call.upgrade()) else {
                return;
            };
            let is_other_trusted = other.is_trusted();
            let mut ways = lock(&self.ways);
            let may_meet = other.site == self.site
                || (ways.is_trusted && is_other_trusted)
                || ways.has_agreed(to, Instant::now());
            if may_meet && may_send(&mut ways) {
                drop(ways);
                other.pass_on(self.made_up, data);
            }
            return;
        }
        let socket = if to.is_ipv4() { &self.v4 } else { &self.v6 };
        if let Some(socket) = socket
            && self.is_fit(to, may_send)
        {
            // If it gets lost, the page's process notices that itself.
            let _ = socket.send_to(data, to);
        }
    }

    /// Gives the page what has come for it.
    fn pass_on(&self, from: SocketAddr, data: &[u8]) {
        if !lock(&self.ways).may_hear(from, data, Instant::now())
            || self.waiting.load(Ordering::Relaxed) >= MOST_WAITING
        {
            return;
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let data = data.to_vec();
        // If the page doesn't listen anymore, it can still have sent that it leaves.
        let _ = self.to_page.send(FromNetwork::Data { from, data });
    }

    fn hear(&self, socket: &UdpSocket) {
        // The longest that there is. On Windows, a longer piece than the buffer would be a failure.
        let mut buffer = vec![0; 1 << 16];
        let mut failures = 0;
        while !self.is_over() {
            match socket.recv_from(&mut buffer) {
                Ok((length, from)) => {
                    failures = 0;
                    let from = SocketAddr::new(from.ip(), from.port());
                    if length <= LONGEST && self.is_fit(from, |_| true) {
                        self.pass_on(from, &buffer[..length]);
                    }
                }
                Err(error) => match error.kind() {
                    // On Windows, the last two tell that something that was sent hasn't arrived.
                    ErrorKind::WouldBlock
                    | ErrorKind::TimedOut
                    | ErrorKind::Interrupted
                    | ErrorKind::ConnectionReset => {}
                    _ if cfg!(windows) && error.raw_os_error() == Some(NET_RESET) => {}
                    _ => {
                        failures += 1;
                        thread::sleep(Duration::from_millis(100));
                        if failures > 50 {
                            warn!("The network for a call is gone: {error}");
                            break;
                        }
                    }
                },
            }
        }
        self.end();
    }

    /// Only for names on the internet, not for those that other devices in the same network have.
    fn find(self: &Arc<Self>, host: String, port: u16) {
        let name = host.trim_end_matches('.').to_ascii_lowercase();
        // Windows would read some other letters as a dot.
        let is_fit = name.is_ascii()
            && name.len() < 254
            && name.contains(['.', ':'])
            && !name.ends_with(".local");
        let may_go_out = self.v4.is_some() && lock(&self.ways).may_go_out();
        let search = (may_go_out && is_fit).then(|| Search::begin(&self.site));
        let Some(search) = search.flatten() else {
            // So that the page doesn't wait for it.
            let _ = self.to_page.send(FromNetwork::Found {
                host,
                port,
                addresses: vec![],
            });
            return;
        };
        // The call can end before that.
        let shared = Arc::downgrade(self);
        spawn(move || {
            let found = (name.as_str(), port).to_socket_addrs();
            let found: HashSet<_> = found.into_iter().flatten().collect();
            drop(search);
            let Some(shared) = shared.upgrade() else {
                return;
            };
            // It doesn't say if one is near, because the page would learn from that where the person is.
            let addresses = {
                let ways = lock(&shared.ways);
                let found = found.into_iter().filter(|it| ways.is_fit(*it));
                found.take(8).collect()
            };
            let _ = shared.to_page.send(FromNetwork::Found {
                host,
                port,
                addresses,
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With parts, each with four bytes in it.
    fn message(kind: u16, number: u8, parts: &[u16]) -> Vec<u8> {
        let mut data = kind.to_be_bytes().to_vec();
        data.extend((8 * parts.len() as u16).to_be_bytes());
        data.extend([0x21, 0x12, 0xa4, 0x42]);
        data.extend([number; 12]);
        for part in parts {
            data.extend(part.to_be_bytes());
            data.extend([0, 4, 1, 2, 3, 4]);
        }
        data
    }

    const SIGNED: [u16; 1] = [0x8];

    #[test]
    fn only_those_who_agree_get_more() {
        let (one, other) = ("1.2.3.4:5".parse().unwrap(), "1.2.3.4:6".parse().unwrap());
        let mut ways = Ways::new(false, false);
        let now = Instant::now();
        let voice = [0x80; 100];
        let send = |ways: &mut Ways, to, data: &[u8]| ways.may_send(to, data, now, || true);
        assert!(!send(&mut ways, one, &voice));
        assert!(send(&mut ways, one, &message(1, 7, &SIGNED)));
        // Something else before, a wrong number, and a wrong address.
        assert!(!ways.may_hear(one, &voice, now));
        assert!(!ways.may_hear(one, &message(0x101, 8, &SIGNED), now));
        assert!(!ways.may_hear(other, &message(0x101, 7, &SIGNED), now));
        assert!(!send(&mut ways, one, &voice) && !send(&mut ways, other, &voice));
        assert!(ways.may_hear(one, &message(0x101, 7, &SIGNED), now));
        assert!(send(&mut ways, one, &voice) && ways.may_hear(one, &voice, now));
        assert!(!send(&mut ways, other, &voice));
        // Each answer counts once, and not for ever.
        assert!(!ways.may_hear(one, &message(0x101, 7, &SIGNED), now));
        let later = now + AGREED;
        assert!(!ways.may_send(one, &voice, later, || true) && !ways.may_hear(one, &voice, later));
    }

    #[test]
    fn a_server_that_tells_an_address_has_not_agreed() {
        let server = "1.2.3.4:5".parse().unwrap();
        let mut ways = Ways::new(false, false);
        let now = Instant::now();
        for (number, (kind, parts)) in [(0x101, &[0x20][..]), (0x111, &SIGNED)].iter().enumerate() {
            let number = number as u8;
            assert!(ways.may_send(server, &message(1, number, &[]), now, || true));
            assert!(ways.may_hear(server, &message(*kind, number, parts), now));
            assert!(!ways.may_send(server, &[0x80; 100], now, || true));
        }
    }

    #[test]
    fn answers_only_go_to_those_who_ask() {
        let one = "1.2.3.4:5".parse().unwrap();
        let mut ways = Ways::new(false, false);
        let now = Instant::now();
        let answer = message(0x101, 7, &SIGNED);
        assert!(!ways.may_send(one, &answer, now, || true));
        assert!(ways.may_hear(one, &message(1, 7, &SIGNED), now));
        assert!(ways.may_send(one, &answer, now, || true));
        assert!(!ways.may_send(one, &answer, now, || true));
        // The limit counts for answers, too.
        assert!(ways.may_hear(one, &message(1, 7, &SIGNED), now));
        assert!(!ways.may_send(one, &answer, now, || false));
    }

    #[test]
    fn pages_cannot_make_up_their_own_messages() {
        let good = message(1, 7, &[0x6, 0x24, 0x8]);
        assert_eq!(stun(&good, true), Some(Stun::Request([7; 12])));
        // A part that others may send, a cut one, something behind it, and another kind of message.
        let strange = message(0x101, 7, &[0x8, 0xc059]);
        assert!(stun(&strange, false).is_some() && stun(&strange, true).is_none());
        assert_eq!(stun(&good[..good.len() - 1], true), None);
        assert_eq!(stun(&[&good[..], &[0; 4]].concat(), true), None);
        assert_eq!(stun(&message(1, 7, &[0x13]), false), None);
        assert_eq!(stun(&message(0x11, 7, &[]), false), None);
        assert_eq!(stun(&message(1, 7, &[0x6; 100]), true), None);
    }

    #[test]
    fn a_website_cannot_ask_everybody_at_once() {
        let asked = (0..1000).filter(|_| may_ask("https://many.example"));
        assert!(asked.count() <= 2 * MOST_REQUESTS as usize);
        assert!(may_ask("https://other.example"));
    }

    #[test]
    fn pages_reach_only_public_addresses() {
        let public = ["8.8.8.8", "172.32.0.1", "2a00:1450::1", "2001:4860::1"];
        let local = [
            "10.1.2.3",
            "192.168.1.1",
            "172.31.0.1",
            "100.64.0.1",
            "fd00::1",
        ];
        let never = [
            "127.0.0.1",
            "0.0.0.0",
            "169.254.169.254",
            "224.0.0.1",
            "255.255.255.255",
            "240.1.1.1",
            "::1",
            "::",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001::1",
        ];
        let (page, person) = (Ways::new(false, false), Ways::new(true, true));
        let is_fit = |ways: &Ways, address: &str| {
            let address: IpAddr = address.parse().unwrap();
            assert!(
                REFUSED_PORTS
                    .iter()
                    .all(|port| !ways.is_fit((address, *port).into()))
            );
            ways.is_fit((address, 3478).into())
        };
        for address in public {
            assert!(
                is_fit(&page, address) && is_fit(&person, address),
                "{address}"
            );
        }
        for address in local {
            assert!(
                !is_fit(&page, address) && is_fit(&person, address),
                "{address}"
            );
        }
        for address in never {
            assert!(
                !is_fit(&page, address) && !is_fit(&person, address),
                "{address}"
            );
        }
    }

    #[test]
    fn a_no_counts_for_calls_that_run() {
        let mut ways = Ways::new(true, true);
        let (local, public) = ("10.1.2.3:4", "8.8.8.8:5");
        let (local, public): (SocketAddr, SocketAddr) =
            (local.parse().unwrap(), public.parse().unwrap());
        assert!(ways.is_fit(local) && ways.is_fit(public));
        ways.is_trusted = false;
        assert!(!ways.is_fit(local) && !ways.is_fit(public));
        ways.has_proxy = false;
        assert!(!ways.is_fit(local) && ways.is_fit(public));
    }

    #[test]
    fn who_has_agreed_stays_after_a_no() {
        let (side, _, _, _) = open("https://stays.example", true);
        let local = "10.1.2.3:4".parse().unwrap();
        lock(&side.0.ways).agreed.insert(local, Instant::now());
        side.trust(false);
        assert!(side.0.is_fit(local, |_| true));
        assert!(!side.0.is_fit("10.1.2.3:5".parse().unwrap(), |_| true));
    }

    #[test]
    fn this_computer_is_near() {
        assert!(is_near("127.0.0.1".parse().unwrap(), true));
        assert!(!is_near("8.8.8.8".parse().unwrap(), false));
        // Only if there is a network.
        for (socket, somebody) in [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")] {
            if let Some(own) = main_address(socket, somebody.parse().unwrap()) {
                assert!(is_near(own, true), "{own}");
            }
        }
    }

    #[test]
    fn a_page_does_not_hear_that_an_address_is_near() {
        let own = main_address("0.0.0.0:0", "192.0.2.1:9".parse().unwrap());
        let Some(own) = own.filter(|own| is_local(*own)) else {
            return;
        };
        let (side, sender, receiver, _) = open("https://near.example", true);
        assert!(!side.0.is_fit((own, 5).into(), |_| true));
        let host = own.to_string();
        sender.send(ToNetwork::Find { host, port: 5 }).unwrap();
        let found = receiver.try_recv_timeout(Duration::from_secs(5));
        let Ok(FromNetwork::Found { addresses, .. }) = found else {
            panic!("there was no answer")
        };
        assert_eq!(addresses, [(own, 5).into()]);
    }

    #[test]
    fn one_website_cannot_take_all_places() {
        let site = "https://full.example";
        let calls: Vec<_> = (0..MOST_CALLS[0]).map(|_| open(site, false)).collect();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        assert!(super::open(caller(site, false), sender).is_none());
        drop(open("https://room.example", false));
        drop(calls);

        let searches: Vec<_> = (0..MOST_SEARCHES[0])
            .map(|_| Search::begin(site).unwrap())
            .collect();
        assert!(Search::begin(site).is_none());
        assert!(Search::begin("https://room.example").is_some());
        drop(searches);
        assert!(Search::begin(site).is_some());
    }

    fn caller(site: &str, is_trusted: bool) -> Caller {
        Caller {
            site: site.into(),
            is_trusted,
            has_proxy: true,
        }
    }

    type Side = (
        Sockets,
        GenericSender<ToNetwork>,
        GenericReceiver<FromNetwork>,
        SocketAddr,
    );

    fn open(site: &str, is_trusted: bool) -> Side {
        let (sender, receiver) = generic_channel::channel().unwrap();
        let sockets = super::open(caller(site, is_trusted), sender).unwrap();
        let Ok(FromNetwork::Open { sender, addresses }) = receiver.recv() else {
            panic!("nothing was opened")
        };
        assert!(is_trusted || addresses.len() == 1);
        assert!(is_made_up(addresses[0].ip()));
        (sockets, sender, receiver, addresses[0])
    }

    fn send(sender: &GenericSender<ToNetwork>, to: SocketAddr, data: &[u8]) {
        let data = data.to_vec();
        sender.send(ToNetwork::Send { to, data }).unwrap();
    }

    #[test]
    fn different_websites_cannot_find_each_other() {
        let request = message(1, 3, &[]);
        for is_trusted in [false, true] {
            let one = open("https://one.example", is_trusted);
            let other = open("https://another.example", is_trusted);
            send(&one.1, other.3, &request);
            let heard = other.2.try_recv_timeout(Duration::from_secs(1));
            assert_eq!(heard.is_ok(), is_trusted);
            if is_trusted {
                // Once they know each other, they go on after a no.
                lock(&one.0.0.ways).agreed.insert(other.3, Instant::now());
                one.0.trust(false);
                send(&one.1, other.3, &request);
                let heard = other.2.try_recv_timeout(Duration::from_secs(5));
                assert!(heard.is_ok());
            }
        }
    }

    #[test]
    fn two_calls_in_this_browser_find_each_other() {
        let site = "https://two.example";
        let (one, other) = (open(site, false), open(site, false));
        send(&one.1, other.3, b"hello");
        send(&one.1, other.3, &message(1, 3, &[]));
        let patience = Duration::from_secs(5);
        let Ok(FromNetwork::Data { from, data }) = other.2.try_recv_timeout(patience) else {
            panic!("nothing has come")
        };
        assert_eq!((from, data), (one.3, message(1, 3, &[])));
        drop(one.0);
        let last = one.2.try_recv_timeout(patience);
        assert!(matches!(last, Ok(FromNetwork::Closed)));
    }
}
