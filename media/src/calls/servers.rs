//! Asks servers how they see this side, because a router at home only has an address of its own for
//! each of its computers (STUN, RFC 8489).

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
/// More servers only say the same.
const MOST_SERVERS: usize = 4;
/// How long all of them have.
const PATIENCE: Duration = Duration::from_secs(5);
/// How long the first answer may take. Each further one may take twice as long as the one before.
const FIRST_WAIT: Duration = Duration::from_millis(400);

struct Question {
    server: SocketAddr,
    number: [u8; 12],
    next: Instant,
    wait: Duration,
}

#[derive(Default)]
pub struct Search {
    servers: Vec<(String, u16)>,
    /// How many of their names still have no addresses.
    unknown: usize,
    /// Those without an answer.
    questions: Vec<Question>,
    /// None while nothing is searched.
    until: Option<Instant>,
}

/// Reads an address such as `stun:stun.example.com:3478`.
fn read(address: &str) -> Option<(String, u16)> {
    let (kind, rest) = address.split_once(':')?;
    // Those that pass everything on can also say how they see this side.
    if !kind.eq_ignore_ascii_case("stun") && !kind.eq_ignore_ascii_case("turn") {
        return None;
    }
    let (rest, options) = rest.split_once('?').unwrap_or((rest, ""));
    if options.eq_ignore_ascii_case("transport=tcp") {
        return None;
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
        _ => (rest, 3478),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then(|| (host.to_owned(), port))
}

impl Search {
    pub fn new(addresses: &[String]) -> Self {
        let mut servers: Vec<_> = addresses.iter().filter_map(|it| read(it)).collect();
        servers.dedup();
        servers.truncate(MOST_SERVERS);
        Self {
            servers,
            ..Self::default()
        }
    }

    /// Returns the servers whose addresses are needed.
    pub fn begin(&mut self) -> Vec<(String, u16)> {
        self.unknown = self.servers.len();
        self.until = Some(Instant::now() + PATIENCE);
        self.servers.clone()
    }

    pub fn found(&mut self, addresses: &[SocketAddr]) {
        self.unknown = self.unknown.saturating_sub(1);
        if self.until.is_none() {
            return;
        }
        // Each way to the network has an address of its own.
        for is_v4 in [true, false] {
            let server = addresses.iter().find(|it| it.is_ipv4() == is_v4);
            let mut number = [0; 12];
            if let Some(server) = server
                && getrandom::fill(&mut number).is_ok()
            {
                self.questions.push(Question {
                    server: *server,
                    number,
                    next: Instant::now(),
                    wait: FIRST_WAIT,
                });
            }
        }
    }

    /// Returns what has to be sent now.
    pub fn ask(&mut self, now: Instant) -> Vec<(SocketAddr, Vec<u8>)> {
        let due = self.questions.iter_mut().filter(|it| it.next <= now);
        let ask = due.map(|question| {
            question.next = now + question.wait;
            question.wait *= 2;
            let message = [&[0, 1, 0, 0][..], &COOKIE, &question.number].concat();
            (question.server, message)
        });
        ask.collect()
    }

    /// When it wants to go on.
    pub fn next(&self) -> Option<Instant> {
        let questions = self.questions.iter().map(|it| it.next);
        questions
            .chain(self.until)
            .min()
            .filter(|_| self.until.is_some())
    }

    /// Whether this was an answer, and how the server sees this side.
    pub fn hear(&mut self, from: SocketAddr, data: &[u8]) -> Option<Option<SocketAddr>> {
        let number = data.get(8..20)?;
        let is_it = |it: &Question| it.server == from && it.number == *number;
        let at = self.questions.iter().position(is_it)?;
        self.questions.remove(at);
        Some(seen_address(data))
    }

    /// Returns true once, when nothing more comes.
    pub fn is_over(&mut self, now: Instant) -> bool {
        let is_done = self.unknown == 0 && self.questions.is_empty();
        let is_over = self.until.is_some_and(|until| is_done || until <= now);
        if is_over {
            self.until = None;
            self.questions.clear();
        }
        is_over
    }
}

/// From the part that is called XOR-MAPPED-ADDRESS. Some routers would change it if it was readable.
fn seen_address(data: &[u8]) -> Option<SocketAddr> {
    let (head, mut rest) = data.split_first_chunk::<20>()?;
    if head[..2] != [1, 1] {
        return None;
    }
    loop {
        let ([kind, more_kind, length, more_length], after) = rest.split_first_chunk()?;
        let length = usize::from(u16::from_be_bytes([*length, *more_length]));
        let (content, _) = after.split_at_checked(length)?;
        if [*kind, *more_kind] == [0, 0x20] {
            let ([_, _, port @ ..], address) = content.split_first_chunk::<4>()?;
            let port = u16::from_be_bytes([port[0] ^ COOKIE[0], port[1] ^ COOKIE[1]]);
            let key = &head[4..];
            let open = |at: usize| address[at] ^ key[at];
            let address: IpAddr = match address.len() {
                4 => std::array::from_fn::<u8, 4, _>(open).into(),
                16 => std::array::from_fn::<u8, 16, _>(open).into(),
                _ => return None,
            };
            return Some(SocketAddr::new(address, port));
        }
        rest = after.get(length.next_multiple_of(4)..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_servers_are_read() {
        let known = |host: &str, port| Some((host.to_owned(), port));
        assert_eq!(read("stun:a.example"), known("a.example", 3478));
        assert_eq!(read("STUN:a.example:19302"), known("a.example", 19302));
        assert_eq!(
            read("turn:a.example:1?transport=udp"),
            known("a.example", 1)
        );
        assert_eq!(read("turn:a.example:1?transport=tcp"), None);
        assert_eq!(read("stun:[2001:db8::1]"), known("2001:db8::1", 3478));
        assert_eq!(read("stun:[2001:db8::1]:7"), known("2001:db8::1", 7));
        assert_eq!(read("stuns:a.example"), None);
        assert_eq!(read("stun:a.example:many"), None);
    }

    /// The example of RFC 5769, 2.2 and 2.3.
    #[test]
    fn answers_are_read() {
        let number = [
            0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
        ];
        let answer = |part: &[u8]| {
            let name = [0x80, 0x22, 0, 0x0b].into_iter().chain(*b"test vector ");
            let length = [0, (16 + part.len()) as u8];
            let head = [1, 1].into_iter().chain(length).chain(COOKIE).chain(number);
            head.chain(name).chain(part.iter().copied()).collect()
        };
        let v4: Vec<u8> = answer(&[0, 0x20, 0, 8, 0, 1, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43]);
        assert_eq!(seen_address(&v4), "192.0.2.1:32853".parse().ok());
        let v6: Vec<u8> = answer(&[
            0, 0x20, 0, 0x14, 0, 2, 0xa1, 0x47, 0x01, 0x13, 0xa9, 0xfa, 0xa5, 0xd3, 0xf1, 0x79,
            0xbc, 0x25, 0xf4, 0xb5, 0xbe, 0xd2, 0xb9, 0xd9,
        ]);
        let expected = "[2001:db8:1234:5678:11:2233:4455:6677]:32853";
        assert_eq!(seen_address(&v6), expected.parse().ok());
        for end in 0..v6.len() {
            assert_eq!(seen_address(&v6[..end]), None);
        }
    }
}
