//! The descriptions that both sides of a call exchange (SDP). str0m makes and applies them. This is
//! for what a page sees of them.

use str0m::media::{Direction, Mid};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Sound,
    Pictures,
    Messages,
    Other,
}

/// What a description says about one track, or about the messages.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub kind: Kind,
    pub mid: String,
    /// As the one who wrote it sees it.
    pub direction: Direction,
    pub streams: Vec<String>,
    pub track: Option<String>,
    pub is_rejected: bool,
}

impl Line {
    pub fn is(&self, mid: &str) -> bool {
        Mid::from(&*self.mid) == Mid::from(mid)
    }
}

pub fn both(one: Direction, other: Direction) -> Direction {
    direction(
        one.is_sending() && other.is_sending(),
        one.is_receiving() && other.is_receiving(),
    )
}

pub fn direction(sends: bool, receives: bool) -> Direction {
    match (sends, receives) {
        (true, true) => Direction::SendRecv,
        (true, false) => Direction::SendOnly,
        (false, true) => Direction::RecvOnly,
        (false, false) => Direction::Inactive,
    }
}

const DIRECTIONS: [(&str, Direction); 4] = [
    ("sendrecv", Direction::SendRecv),
    ("sendonly", Direction::SendOnly),
    ("recvonly", Direction::RecvOnly),
    ("inactive", Direction::Inactive),
];

/// What comes before the first line with "m=", and the parts that begin with one.
fn parts(text: &str) -> Vec<Vec<&str>> {
    let mut parts = vec![vec![]];
    for line in text.lines().map(str::trim_end).filter(|it| !it.is_empty()) {
        if line.starts_with("m=") {
            parts.push(vec![]);
        }
        parts.last_mut().unwrap().push(line);
    }
    parts
}

fn read(head: &[&str], part: &[&str]) -> Line {
    let mut first = part[0].trim_start_matches("m=").split_whitespace();
    let kind = match first.next() {
        Some("audio") => Kind::Sound,
        Some("video") => Kind::Pictures,
        Some("application") => Kind::Messages,
        _ => Kind::Other,
    };
    let values = |name: &'static str| {
        let lines = part.iter().filter_map(|line| line.strip_prefix("a="));
        lines.filter_map(move |line| line.strip_prefix(name))
    };
    let mid = values("mid:").next().unwrap_or_default().to_owned();
    let is_bundled = (head.iter())
        .filter_map(|line| line.strip_prefix("a=group:BUNDLE"))
        .any(|mids| mids.split_whitespace().any(|it| it == mid));
    let all = part
        .iter()
        .chain(head)
        .filter_map(|it| it.strip_prefix("a="));
    let direction = all.filter_map(|it| DIRECTIONS.iter().find(|(name, _)| *name == it));
    let (mut streams, mut track) = (vec![], None);
    for msid in values("msid:") {
        let mut names = msid.split_whitespace();
        streams.extend(names.next().filter(|it| *it != "-").map(str::to_owned));
        track = track.or(names.next().map(str::to_owned));
    }
    Line {
        kind,
        direction: (direction.map(|(_, direction)| *direction).next())
            .unwrap_or(Direction::SendRecv),
        streams,
        track,
        is_rejected: first.next() == Some("0") && !is_bundled,
        mid,
    }
}

pub fn lines(text: &str) -> Vec<Line> {
    let parts = parts(text);
    parts[1..].iter().map(|it| read(&parts[0], it)).collect()
}

/// Says something else about direction, streams and track, where `change` has something.
pub fn change(text: &str, change: impl Fn(&Line) -> Option<Line>) -> String {
    let parts = parts(text);
    let mut all: Vec<String> = parts[0].iter().map(|line| (*line).to_owned()).collect();
    for part in &parts[1..] {
        let Some(new) = change(&read(&parts[0], part)) else {
            all.extend(part.iter().map(|line| (*line).to_owned()));
            continue;
        };
        let is_old = |line: &str| {
            let name = line.strip_prefix("a=").unwrap_or_default();
            name.starts_with("msid:")
                || DIRECTIONS.iter().any(|(direction, _)| *direction == name)
                || (name.starts_with("ssrc:") && name.contains(" msid:"))
        };
        for line in part.iter().filter(|line| !is_old(line)) {
            all.push((*line).to_owned());
            if line.starts_with("a=mid:") {
                let found = DIRECTIONS.iter().find(|(_, it)| *it == new.direction);
                all.extend(found.map(|(name, _)| format!("a={name}")));
                if let Some(track) = new.track.as_ref().filter(|_| new.direction.is_sending()) {
                    let none = ["-".to_owned()];
                    let streams = if new.streams.is_empty() {
                        &none
                    } else {
                        &*new.streams
                    };
                    all.extend(streams.iter().map(|it| format!("a=msid:{it} {track}")));
                }
            }
        }
    }
    all.push(String::new());
    all.join("\r\n")
}

/// Adds one more address, for those who send the whole description once all are found.
pub fn with_candidate(text: &str, candidate: &str) -> String {
    let mut parts = text.splitn(3, "\r\nm=");
    let (Some(head), Some(first)) = (parts.next(), parts.next()) else {
        return text.to_owned();
    };
    let candidate = candidate.trim_start_matches("a=");
    if first.contains(candidate) {
        return text.to_owned();
    }
    let first = first.trim_end();
    let rest = parts
        .next()
        .map_or(String::from("\r\n"), |rest| format!("\r\nm={rest}"));
    format!("{head}\r\nm={first}\r\na={candidate}{rest}")
}

/// How many bytes one message may have for the one who wrote it (RFC 8841).
pub fn longest_message(text: &str) -> usize {
    let mut lines = text.lines();
    let size = lines.find_map(|line| line.strip_prefix("a=max-message-size:"));
    match size.and_then(|size| size.trim().parse().ok()) {
        Some(0) => usize::MAX,
        Some(size) => size,
        None => 64 * 1024,
    }
}

/// The name that a side gives itself for finding a way.
pub fn user(text: &str) -> Option<&str> {
    let mut lines = text.lines();
    lines.find_map(|line| line.strip_prefix("a=ice-ufrag:").map(str::trim))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "v=0\r\na=group:BUNDLE 0 1 2\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\n\
        a=recvonly\r\nm=video 0 UDP/TLS/RTP/SAVPF 96\r\na=mid:1\r\na=msid:one cat\r\na=msid:two cat\r\n\
        a=ssrc:5 msid:one cat\r\na=ssrc:5 cname:x\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
        a=mid:2\r\nm=video 0 UDP/TLS/RTP/SAVPF 96\r\na=mid:3\r\na=inactive\r\n";

    #[test]
    fn descriptions_are_read() {
        let lines = lines(TEXT);
        let kinds: Vec<_> = lines.iter().map(|line| line.kind).collect();
        let pictures = Kind::Pictures;
        assert_eq!(kinds, [Kind::Sound, pictures, Kind::Messages, pictures]);
        assert_eq!(lines[0].direction, Direction::RecvOnly);
        assert_eq!(lines[1].streams, ["one", "two"]);
        assert_eq!(lines[1].track.as_deref(), Some("cat"));
        assert_eq!(lines[1].direction, Direction::SendRecv);
        let rejected: Vec<_> = lines.iter().map(|line| line.is_rejected).collect();
        assert_eq!(rejected, [false, false, false, true]);
    }

    #[test]
    fn messages_have_a_longest_size() {
        let size = |line| longest_message(&format!("{TEXT}{line}"));
        assert_eq!(size(""), 65536);
        assert_eq!(size("a=max-message-size:100\r\n"), 100);
        assert_eq!(size("a=max-message-size:0\r\n"), usize::MAX);
    }

    #[test]
    fn descriptions_are_changed() {
        let text = change(TEXT, |line| {
            line.is("1").then(|| Line {
                direction: Direction::SendOnly,
                streams: vec![],
                track: Some("dog".into()),
                ..line.clone()
            })
        });
        let wanted = "a=mid:1\r\na=sendonly\r\na=msid:- dog\r\na=ssrc:5 cname:x\r\nm=application";
        assert!(text.contains(wanted), "{text}");
        assert!(!text.contains(" cat"));
        assert_eq!(lines(&text)[0], lines(TEXT)[0]);
    }
}
