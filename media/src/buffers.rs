//! What a page has handed over to its `MediaSource`: packets in memory, which the page can add to,
//! replace and remove while the player reads them.
//!
//! The rules are in <https://www.w3.org/TR/media-source-2/>. A "coded frame" there is a [`Packet`]
//! here, and a "track buffer" is a [`Stream`].

use std::collections::{BTreeMap, VecDeque};
use std::iter;
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use servo_media::SupportsMediaType;

use crate::bare::Bare;
use crate::demux::{
    Demuxer, Event, Header, Input, LONGEST, Packet, Pieces, SECOND, Step, Stop, Time, Track,
    seconds,
};
use crate::kinds;
use crate::mp4::Mp4;
use crate::webm::Webm;

/// In bytes, as in Chrome. The page has to remove something before it can add more.
const MOST_VIDEO: usize = 150 << 20;
const MOST_SOUND: usize = 12 << 20;
/// What keeping a packet takes besides its data.
pub const PACKET: usize = 200;
/// An element or box that isn't complete yet. The readers don't take larger ones.
const MOST_WAITING: usize = 65 << 20;
const MOST_SOURCES: usize = 16;

/// The segments of many websites don't quite fit together. Shorter gaps than this are played over.
const GAP: Time = SECOND / 8;
/// Shorter ones than this aren't even told to the page.
const SMALL_GAP: Time = SECOND / 20;
/// Times in files are often rounded.
const ROUNDING: Time = 1000;
/// How far a track is read when another one lacks data. The player wants less than this.
const AHEAD: Time = 4 * SECOND;

type Span = Range<Time>;

/// Shared between the page's code, which adds, and the player, which reads.
#[derive(Clone, Default)]
pub struct Buffers(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    sources: Vec<Source>,
    /// In seconds, exactly as the page set it. Not a number before anything is known.
    duration: f64,
    /// The page said that nothing more comes.
    is_ended: bool,
    live: Option<Range<f64>>,
    /// All sources have a header, so the player knows the tracks. There can't be more after that.
    is_complete: bool,
    /// For sources and tracks.
    last_id: u32,

    is_closed: bool,
    is_interrupted: bool,
    has_started: bool,
    /// The player got everything up to the end.
    was_read: bool,
    /// Tracks that were taken away, and the player doesn't know it yet.
    gone: Vec<u32>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            sources: vec![],
            duration: f64::NAN,
            is_ended: false,
            live: None,
            is_complete: false,
            last_id: 0,
            is_closed: false,
            is_interrupted: false,
            has_started: false,
            was_read: false,
            gone: vec![],
        }
    }
}

/// How the packets of a `SourceBuffer` are changed before they are kept. Times are in seconds, so
/// that a page reads exactly what it set.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Segments follow each other, no matter what times they have.
    pub is_sequence: bool,
    pub offset: f64,
    /// Only what lies inside of this is kept.
    pub window: Range<f64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            is_sequence: false,
            offset: 0.,
            window: 0. ..f64::INFINITY,
        }
    }
}

enum Format {
    Webm(Webm),
    Mp4(Mp4),
    Bare(Bare),
}

/// A `SourceBuffer`.
struct Source {
    id: u32,
    pieces: Pieces,
    format: Format,
    needs_header: bool,
    /// At most one with pictures and one with sound.
    streams: Vec<Stream>,
    settings: Settings,
    /// Where the next packet belongs, in a sequence.
    group_start: Option<Time>,
    group_end: Time,
    /// Counts clusters and fragments.
    segment: u64,
}

struct Stream {
    /// With an id that is the same as long as the player plays.
    track: Arc<Track>,
    /// The id of the track in the page's data.
    number: u32,
    /// The player only plays one track of each kind.
    is_active: bool,
    /// By the time of the first packet.
    groups: BTreeMap<Time, Group>,
    bytes: usize,
    /// At least as long as the longest group.
    longest: Time,
    /// Counts groups.
    last_id: u64,

    /// The group that is being added to.
    adding: Option<Time>,
    last: Option<Last>,
    /// The end of what was added without a break.
    added_until: Option<Time>,
    needs_key: bool,
    /// How long a packet probably is if the data doesn't say so.
    usual: Time,

    reading: Reading,
}

/// A packet where decoding can start, and those after it that need it.
struct Group {
    id: u64,
    packets: Vec<Packet>,
    end: Time,
}

/// The packet that was added last.
struct Last {
    decode_time: Time,
    duration: Time,
    segment: u64,
}

/// Where the player reads. The page can change everything under it.
#[derive(Default)]
struct Reading {
    /// The group by its time and id, and how many of its packets were read.
    group: Option<(Time, u64, usize)>,
    /// What was left of a group when the page replaced it. This is still needed until the next
    /// place where decoding can start.
    rest: VecDeque<Packet>,
    /// Everything before this was read.
    until: Time,
}

enum Place {
    Rest,
    Group(Time, usize),
}

/// Whether a page can make a `SourceBuffer` for this type, like `kinds::support`.
pub fn support(kind: &str) -> SupportsMediaType {
    match Format::new(kind) {
        None => SupportsMediaType::No,
        // The type already says which codec it is, and there can't be another word about it.
        Some(Format::Bare(_)) if kind.contains(';') => SupportsMediaType::No,
        Some(Format::Bare(_)) => SupportsMediaType::Probably,
        Some(_) => kinds::support(kind),
    }
}

/// The nearest time to a number that a page can choose freely.
fn time(seconds: f64) -> Time {
    limit((seconds * SECOND as f64).round() as Time)
}

/// Sums of a few such times still fit.
fn limit(time: Time) -> Time {
    time.clamp(-LONGEST, LONGEST)
}

fn end(packet: &Packet) -> Time {
    packet.time + packet.duration.unwrap_or(0)
}

/// The parts that are in all of these. At the end, a track that is shorter than others doesn't
/// hold them up.
fn common(mut all: Vec<Vec<Span>>, is_ended: bool) -> Vec<Span> {
    let last = |spans: &Vec<Span>| spans.last().map(|span| span.end);
    let Some(end) = all.iter().filter_map(last).max() else {
        return vec![];
    };
    if is_ended {
        all.iter_mut()
            .filter_map(|spans| spans.last_mut())
            .for_each(|span| span.end = end);
    }
    all.iter()
        .fold(iter::once(0..end).collect(), |common: Vec<Span>, spans| {
            let overlaps = common.iter().flat_map(|one| {
                spans
                    .iter()
                    .map(|other| one.start.max(other.start)..one.end.min(other.end))
            });
            overlaps.filter(|span| !span.is_empty()).collect()
        })
}

impl Format {
    fn new(kind: &str) -> Option<Self> {
        match kind.split(';').next()?.trim().to_ascii_lowercase().as_str() {
            "video/webm" | "audio/webm" => Some(Self::Webm(Webm::new())),
            "video/mp4" | "audio/mp4" => Some(Self::Mp4(Mp4::new())),
            "audio/mpeg" => Some(Self::Bare(Bare::new(true))),
            "audio/aac" => Some(Self::Bare(Bare::new(false))),
            _ => None,
        }
    }

    fn next(&mut self, pieces: &mut Pieces) -> Step<Event> {
        match self {
            Self::Webm(webm) => webm.next(pieces),
            Self::Mp4(mp4) => mp4.next(pieces),
            Self::Bare(bare) => bare.next(pieces),
        }
    }

    fn position(&self) -> u64 {
        match self {
            Self::Webm(webm) => webm.position(),
            Self::Mp4(mp4) => mp4.position(),
            Self::Bare(bare) => bare.position(),
        }
    }

    fn is_in_segment(&self) -> bool {
        match self {
            Self::Webm(webm) => webm.is_in_segment(),
            Self::Mp4(mp4) => mp4.is_in_segment(),
            Self::Bare(_) => false,
        }
    }

    /// <https://www.w3.org/TR/media-source-2/#sourcebuffer-generate-timestamps-flag>
    fn has_no_times(&self) -> bool {
        matches!(self, Self::Bare(_))
    }

    fn restart(&mut self, position: u64) {
        match self {
            Self::Webm(webm) => webm.restart(position),
            Self::Mp4(mp4) => mp4.restart(position),
            Self::Bare(bare) => bare.restart(position),
        }
    }
}

impl Stream {
    fn new(id: u32, track: &Track, is_active: bool) -> Self {
        let is_video = track.codec.is_video();
        Self {
            track: Arc::new(Track {
                id,
                ..track.clone()
            }),
            number: track.id,
            is_active,
            groups: BTreeMap::new(),
            bytes: 0,
            longest: 0,
            last_id: 0,
            adding: None,
            last: None,
            added_until: None,
            needs_key: true,
            usual: if is_video { SECOND / 30 } else { SECOND / 50 },
            reading: Reading::default(),
        }
    }

    fn is_video(&self) -> bool {
        self.track.codec.is_video()
    }

    /// What is added next has nothing to do with what was before.
    fn restart(&mut self) {
        self.last = None;
        self.added_until = None;
        self.needs_key = true;
    }

    fn spans(&self, gap: Time) -> Vec<Span> {
        let mut spans: Vec<Span> = vec![];
        for (&start, group) in &self.groups {
            match spans.last_mut() {
                Some(last) if start <= last.end + gap => last.end = last.end.max(group.end),
                _ => spans.push(start..group.end),
            }
        }
        spans
    }

    /// Corrects how long the last packet is, now that the next one is known.
    fn stretch_last(&mut self, duration: Time) {
        let group = self.adding.and_then(|start| self.groups.get_mut(&start));
        if let Some(group) = group
            && let Some(last) = group.packets.last_mut()
        {
            last.duration = Some(duration);
            group.end = end(last);
            self.added_until = Some(group.end);
            self.longest = self.longest.max(duration);
        }
        if duration > 0 && duration < SECOND {
            self.usual = duration;
        }
    }

    fn add(&mut self, packet: Packet) {
        let end = end(&packet);
        self.bytes += packet.data.len() + PACKET;
        if packet.is_key {
            let start = packet.time;
            self.adding = Some(start);
            self.last_id += 1;
            let group = Group {
                id: self.last_id,
                packets: vec![packet],
                end,
            };
            // Everything at this time was removed before, unless the times are out of order.
            if let Some(old) = self.groups.insert(start, group) {
                self.forget(&old.packets);
            }
        } else if let Some(group) = self.adding.and_then(|start| self.groups.get_mut(&start)) {
            group.packets.push(packet);
            group.end = group.end.max(end);
        }
        if let Some(start) = self.adding {
            self.longest = self.longest.max(end - start);
        }
    }

    fn forget(&mut self, packets: &[Packet]) {
        self.bytes -= packets
            .iter()
            .map(|packet| packet.data.len() + PACKET)
            .sum::<usize>();
    }

    /// Removes the packets that are shown in this time, and those that need them.
    fn remove(&mut self, span: Span, is_replaced: bool) {
        let is_near = |(start, _): &(&Time, &Group)| **start + self.longest >= span.start;
        let near = self.groups.range(..span.end).rev().take_while(is_near);
        let hits: Vec<_> = near
            // Most packets are added right after the others of their group, which can be many.
            .filter(|(_, group)| group.end > span.start)
            .filter_map(|(&start, group)| {
                let first = group
                    .packets
                    .iter()
                    .position(|packet| span.contains(&packet.time))?;
                Some((start, first))
            })
            .collect();
        for (start, first) in hits {
            self.cut(start, first, is_replaced);
        }
        if !is_replaced
            && self
                .reading
                .rest
                .iter()
                .any(|packet| span.contains(&packet.time))
        {
            self.reading.rest.clear();
        }
    }

    /// Removes the packets of a group from this one on.
    fn cut(&mut self, start: Time, first: usize, is_replaced: bool) {
        let Some(group) = self.groups.get_mut(&start) else {
            return;
        };
        let mut cut = group.packets.split_off(first);
        let id = group.id;
        group.end = group.packets.iter().map(end).max().unwrap_or(start);
        if group.packets.is_empty() {
            self.groups.remove(&start);
        }
        self.forget(&cut);
        if self.adding == Some(start) {
            self.adding = None;
            self.needs_key = true;
        }
        if is_replaced
            && let Some((_, reading, count)) = self.reading.group
            && reading == id
        {
            let read = count.saturating_sub(first).min(cut.len());
            self.reading.rest = cut.split_off(read).into();
        }
    }

    /// The packet that the player needs next.
    fn upcoming(&self) -> Option<(Place, &Packet)> {
        let group = |start: Time, index: usize| {
            Some((
                Place::Group(start, index),
                self.groups.get(&start)?.packets.get(index)?,
            ))
        };
        let reading = &self.reading;
        let was_read = |group: &Group| reading.group.is_some_and(|(_, id, _)| id == group.id);
        if let Some((start, _, index)) = reading.group
            && self.groups.get(&start).is_some_and(was_read)
            && let Some(next) = group(start, index)
        {
            return Some(next);
        }
        if let Some(packet) = reading.rest.front() {
            let new = self.groups.range(reading.until - ROUNDING..).next();
            return match new {
                Some((&start, _)) if start <= packet.time => group(start, 0),
                _ => Some((Place::Rest, packet)),
            };
        }
        let before = self.groups.range(..=reading.until).next_back();
        if let Some((&start, found)) = before
            && found.end > reading.until
            && !was_read(found)
        {
            return group(start, 0);
        }
        let (&start, _) = self
            .groups
            .range(reading.until..)
            .find(|(_, group)| !was_read(group))?;
        if start - reading.until <= GAP {
            group(start, 0)
        } else {
            None
        }
    }

    fn read(&mut self) -> Option<Packet> {
        let (place, packet) = self.upcoming()?;
        let packet = packet.clone();
        match place {
            Place::Rest => drop(self.reading.rest.pop_front()),
            Place::Group(start, index) => {
                let id = self.groups.get(&start)?.id;
                self.reading.group = Some((start, id, index + 1));
                self.reading.rest.clear();
            }
        }
        self.reading.until = self.reading.until.max(end(&packet));
        Some(packet)
    }

    /// Nothing is left, not even after a gap.
    fn is_read(&self) -> bool {
        self.upcoming().is_none() && self.groups.range(self.reading.until + 1..).next().is_none()
    }
}

impl Source {
    /// The most bytes, and how many there are.
    fn size(&self) -> (usize, usize) {
        let most = |stream: &Stream| {
            if stream.is_video() {
                MOST_VIDEO
            } else {
                MOST_SOUND
            }
        };
        let most = self.streams.iter().map(most).sum();
        let bytes: usize = self.streams.iter().map(|stream| stream.bytes).sum();
        (
            if most == 0 { MOST_VIDEO } else { most },
            bytes + self.pieces.len(),
        )
    }

    /// Reads what the page added. What came before something broken is kept.
    fn append(
        &mut self,
        data: &[u8],
        last_id: &mut u32,
        others: &[bool],
        duration: &mut f64,
    ) -> Result<(), &'static str> {
        self.pieces.push(data);
        let result = loop {
            let result = match self.format.next(&mut self.pieces) {
                Ok(Event::Header(header)) => {
                    if duration.is_nan() {
                        *duration = header.duration.map_or(f64::INFINITY, seconds);
                    }
                    self.take_header(&header, last_id, others)
                }
                Ok(Event::Segment) if self.needs_header => Err("a segment before its header"),
                Ok(Event::Segment) => {
                    self.segment += 1;
                    Ok(())
                }
                Ok(Event::Packet(packet)) => self
                    .add(packet)
                    .map(|end| *duration = duration.max(seconds(end))),
                Ok(Event::Unknown) if self.format.is_in_segment() => Err("this isn't a packet"),
                Ok(Event::End) => Err("something without a size"),
                Ok(_) => Ok(()),
                Err(Stop::NeedMore) => break Ok(()),
                Err(Stop::Broken(message)) => Err(message),
                Err(Stop::Interrupted | Stop::TooShort | Stop::LetGo) => {
                    Err("something is cut off")
                }
            };
            if result.is_err() {
                break result;
            }
        };
        self.pieces.forget_before(self.format.position());
        // Also if it's only skipped, because broken data often says that it goes on for very long.
        let skipped = self.format.position().saturating_sub(self.pieces.end());
        if self.pieces.len() > MOST_WAITING || skipped > MOST_WAITING as u64 {
            return Err("something is too large");
        }
        result
    }

    /// <https://www.w3.org/TR/media-source-2/#sourcebuffer-init-segment-received>
    fn take_header(
        &mut self,
        header: &Header,
        last_id: &mut u32,
        others: &[bool],
    ) -> Result<(), &'static str> {
        if matches!(&self.format, Format::Mp4(mp4) if !mp4.is_fragmented()) {
            return Err("this file isn't made of fragments");
        }
        let find = |is_video| {
            header
                .tracks
                .iter()
                .find(|track| track.codec.is_video() == is_video)
        };
        let tracks: Vec<_> = [true, false].into_iter().filter_map(find).collect();
        if tracks.is_empty() {
            return Err("nothing in this data can be played");
        }
        if self.streams.is_empty() {
            for track in tracks {
                *last_id += 1;
                let is_active = !others.contains(&track.codec.is_video());
                self.streams.push(Stream::new(*last_id, track, is_active));
            }
        } else {
            let is_same = tracks.len() == self.streams.len()
                && tracks
                    .iter()
                    .zip(&self.streams)
                    .all(|(track, stream)| track.codec.is_video() == stream.is_video());
            if !is_same {
                return Err("the tracks have changed");
            }
            for (track, stream) in tracks.into_iter().zip(&mut self.streams) {
                stream.number = track.id;
                stream.needs_key = true;
                let track = Track {
                    id: stream.track.id,
                    ..track.clone()
                };
                // The decoder is only made anew if something has changed.
                if *stream.track != track {
                    stream.track = Arc::new(track);
                }
            }
        }
        self.needs_header = false;
        Ok(())
    }

    /// Returns the end of the packet, or zero if it isn't kept.
    /// <https://www.w3.org/TR/media-source-2/#sourcebuffer-coded-frame-processing>
    fn add(&mut self, mut packet: Packet) -> Result<Time, &'static str> {
        let Some(at) = self
            .streams
            .iter()
            .position(|stream| stream.number == packet.track)
        else {
            return Ok(0);
        };
        let (time, decode_time) = loop {
            if self.settings.is_sequence
                && let Some(start) = self.group_start.take()
            {
                self.settings.offset = seconds(start - packet.time);
                self.group_end = start;
                self.streams
                    .iter_mut()
                    .for_each(|stream| stream.needs_key = true);
            }
            let offset = self::time(self.settings.offset);
            let time = limit(packet.time + offset);
            let decode_time = limit(packet.decode_time + offset);
            let stream = &mut self.streams[at];
            let Some(last) = &stream.last else {
                break (time, decode_time);
            };
            let passed = decode_time - last.decode_time;
            // WebM only says when a block starts, and often nothing about how long it is.
            let is_guessed = matches!(self.format, Format::Webm(_));
            let follows = passed >= 0 && passed <= 2 * last.duration;
            if is_guessed && passed >= 0 && (follows || last.segment == self.segment) {
                if !stream.needs_key {
                    stream.stretch_last(passed);
                }
            } else if !follows {
                if self.settings.is_sequence {
                    self.group_start = Some(self.group_end);
                } else {
                    self.group_end = time;
                }
                self.streams.iter_mut().for_each(Stream::restart);
                continue;
            }
            break (time, decode_time);
        };
        let stream = &mut self.streams[at];
        let duration = packet
            .duration
            .filter(|&duration| duration > 0)
            .unwrap_or(stream.usual);
        let duration = duration.min(LONGEST);
        let end = time + duration;
        let window = &self.settings.window;
        if time < self::time(window.start) || end > self::time(window.end) {
            stream.needs_key = true;
            return Ok(0);
        }
        if stream.needs_key && !packet.is_key {
            return Ok(0);
        }
        match stream.added_until {
            None => stream.remove(time - ROUNDING..end, true),
            Some(until) if until <= time => stream.remove(until..end, true),
            Some(_) => {}
        }
        stream.needs_key = false;
        packet.track = stream.track.id;
        packet.time = time;
        packet.decode_time = decode_time;
        packet.duration = Some(duration);
        packet.setup = Some(stream.track.clone());
        stream.add(packet);
        stream.last = Some(Last {
            decode_time,
            duration,
            segment: self.segment,
        });
        stream.added_until = Some(stream.added_until.map_or(end, |until| until.max(end)));
        self.group_end = self.group_end.max(end);
        // Hostile data can have many packets in a few bytes.
        let (most, bytes) = self.size();
        if bytes > 2 * most {
            Err("too many packets")
        } else {
            Ok(end)
        }
    }

    /// <https://www.w3.org/TR/media-source-2/#sourcebuffer-reset-parser-state>
    fn restart(&mut self) {
        self.streams.iter_mut().for_each(Stream::restart);
        if self.settings.is_sequence {
            self.group_start = Some(self.group_end);
        }
        let end = self.pieces.end();
        self.pieces.forget_before(end);
        self.format.restart(end);
    }

    /// Removes what is farthest from the place that is played, until this many bytes fit.
    /// <https://www.w3.org/TR/media-source-2/#sourcebuffer-coded-frame-eviction>
    fn make_room(&mut self, position: Time, length: usize) -> bool {
        let (most, bytes) = self.size();
        let mut missing = (bytes + length).saturating_sub(most);
        for stream in &mut self.streams {
            let current = stream
                .groups
                .range(..=position)
                .next_back()
                .map(|(&start, _)| start);
            while missing > 0 {
                let first = stream.groups.keys().next().copied();
                let last = stream.groups.keys().next_back().copied();
                let start = match (first, last) {
                    (Some(first), _) if Some(first) < current && Some(first) != stream.adding => {
                        first
                    }
                    // The page may be about to add what comes before this.
                    (_, Some(last)) if last > position && Some(last) > stream.adding => last,
                    _ => break,
                };
                let bytes = stream.bytes;
                stream.cut(start, 0, false);
                missing = missing.saturating_sub(bytes - stream.bytes);
            }
        }
        missing == 0
    }

    fn spans(&self, is_ended: bool) -> Vec<Span> {
        common(
            self.streams
                .iter()
                .map(|stream| stream.spans(SMALL_GAP))
                .collect(),
            is_ended,
        )
    }
}

impl State {
    fn source(&mut self, id: u32) -> Option<&mut Source> {
        self.sources.iter_mut().find(|source| source.id == id)
    }

    fn active(&self) -> impl Iterator<Item = &Stream> {
        self.sources
            .iter()
            .flat_map(|source| &source.streams)
            .filter(|stream| stream.is_active)
    }

    fn active_mut(&mut self) -> impl Iterator<Item = &mut Stream> {
        let streams = self
            .sources
            .iter_mut()
            .flat_map(|source| &mut source.streams);
        streams.filter(|stream| stream.is_active)
    }

    /// What the player has to know next. `None` means that it has to wait.
    fn next(&mut self) -> Option<Event> {
        if !self.has_started {
            if !self.is_complete {
                return None;
            }
            self.has_started = true;
            return Some(Event::Header(self.header()));
        }
        if let Some(id) = self.gone.pop() {
            return Some(Event::Gone(id));
        }
        if self.was_read && !self.is_ended {
            self.was_read = false;
            return Some(Event::More);
        }
        let is_ended = self.is_ended;
        let is_over = |stream: &Stream| is_ended && stream.is_read();
        let waiting = self.active().filter(|stream| !is_over(stream));
        let Some(slowest) = waiting.map(|stream| stream.reading.until).min() else {
            if self.was_read || !is_ended {
                return None;
            }
            self.was_read = true;
            return Some(Event::End);
        };
        let ready = self
            .active_mut()
            .filter(|stream| stream.reading.until <= slowest.saturating_add(AHEAD));
        let ready = ready.filter_map(|stream| Some((stream.upcoming()?.1.decode_time, stream)));
        let (_, first) = ready.min_by_key(|(decode_time, _)| *decode_time)?;
        first.read().map(Event::Packet)
    }

    fn header(&self) -> Header {
        Header {
            tracks: self
                .active()
                .map(|stream| (*stream.track).clone())
                .collect(),
            duration: None,
        }
    }
}

fn in_seconds(spans: Vec<Span>) -> Vec<Range<f64>> {
    spans
        .into_iter()
        .map(|span| seconds(span.start)..seconds(span.end))
        .collect()
}

/// For the page's code.
impl Buffers {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change<T>(&self, action: impl FnOnce(&mut State) -> T) -> T {
        let result = action(&mut self.state());
        self.0.changed.notify_all();
        result
    }

    /// Makes a source, and returns its id. `None` if there can't be more of them.
    pub fn add_source(&self, kind: &str) -> Option<u32> {
        let format = Format::new(kind)?;
        let settings = Settings {
            is_sequence: format.has_no_times(),
            ..Settings::default()
        };
        self.change(|state| {
            if state.is_complete || state.sources.len() >= MOST_SOURCES {
                return None;
            }
            state.last_id += 1;
            state.sources.push(Source {
                id: state.last_id,
                pieces: Pieces::default(),
                format,
                needs_header: true,
                streams: vec![],
                settings,
                group_start: None,
                group_end: 0,
                segment: 0,
            });
            Some(state.last_id)
        })
    }

    pub fn remove_source(&self, id: u32) {
        self.change(|state| {
            let Some(at) = state.sources.iter().position(|source| source.id == id) else {
                return;
            };
            let source = state.sources.remove(at);
            let active = source.streams.iter().filter(|stream| stream.is_active);
            state.gone.extend(active.map(|stream| stream.track.id));
        });
    }

    pub fn change_kind(&self, id: u32, kind: &str) {
        self.change(|state| {
            if let Some(source) = state.source(id)
                && let Some(format) = Format::new(kind)
            {
                source.restart();
                source.pieces = Pieces::default();
                source.settings.is_sequence |= format.has_no_times();
                source.format = format;
                source.needs_header = true;
            }
        });
    }

    pub fn append(&self, id: u32, data: &[u8]) -> Result<(), &'static str> {
        self.change(|state| {
            let others = state.sources.iter().filter(|source| source.id != id);
            let others = others
                .flat_map(|source| &source.streams)
                .filter(|stream| stream.is_active);
            let others: Vec<_> = others.map(Stream::is_video).collect();
            let source = state.sources.iter_mut().find(|source| source.id == id);
            let source = source.ok_or("this was removed")?;
            source.append(data, &mut state.last_id, &others, &mut state.duration)
        })
    }

    /// Whether this many bytes can be added, after removing what isn't needed.
    pub fn make_room(&self, id: u32, position: f64, length: usize) -> bool {
        self.change(|state| {
            state
                .source(id)
                .is_none_or(|source| source.make_room(time(position), length))
        })
    }

    /// Forgets a segment that isn't complete.
    pub fn restart(&self, id: u32) {
        self.change(|state| state.source(id).map(Source::restart));
    }

    /// Removes everything from the first of these times up to the second.
    pub fn remove(&self, id: u32, span: Range<f64>) {
        self.change(|state| {
            for stream in state
                .source(id)
                .into_iter()
                .flat_map(|source| &mut source.streams)
            {
                let next = stream.groups.range(time(span.end)..).next();
                let end = next.map_or(LONGEST, |(&start, _)| start);
                stream.remove(time(span.start)..end, false);
            }
        });
    }

    pub fn settings(&self, id: u32) -> Settings {
        self.state()
            .source(id)
            .map(|source| source.settings.clone())
            .unwrap_or_default()
    }

    /// Whether the packets can only follow each other.
    pub fn has_no_times(&self, id: u32) -> bool {
        self.state()
            .source(id)
            .is_some_and(|source| source.format.has_no_times())
    }

    pub fn set_window(&self, id: u32, window: Range<f64>) {
        self.change(|state| {
            if let Some(source) = state.source(id) {
                source.settings.window = window;
            }
        });
    }

    pub fn set_offset(&self, id: u32, offset: f64) {
        self.change(|state| {
            if let Some(source) = state.source(id) {
                source.settings.offset = offset;
                if source.settings.is_sequence {
                    source.group_start = Some(time(offset));
                }
            }
        });
    }

    pub fn set_sequence(&self, id: u32, is_sequence: bool) {
        self.change(|state| {
            if let Some(source) = state.source(id) {
                source.settings.is_sequence = is_sequence;
                if is_sequence {
                    source.group_start = Some(source.group_end);
                }
            }
        });
    }

    /// Whether a cluster or fragment isn't complete yet.
    pub fn is_in_segment(&self, id: u32) -> bool {
        self.state()
            .source(id)
            .is_some_and(|source| source.format.is_in_segment())
    }

    /// Whether the player uses this.
    pub fn is_active(&self, id: u32) -> bool {
        let is_active = |source: &mut Source| source.streams.iter().any(|stream| stream.is_active);
        self.state().source(id).is_some_and(is_active)
    }

    /// The tracks, once: as soon as every source has a header.
    pub fn take_header(&self) -> Option<Header> {
        self.change(|state| {
            let has_header = |source: &Source| !source.streams.is_empty();
            if state.is_complete
                || state.sources.is_empty()
                || !state.sources.iter().all(has_header)
            {
                return None;
            }
            state.is_complete = true;
            Some(state.header())
        })
    }

    pub fn source_buffered(&self, id: u32) -> Vec<Range<f64>> {
        let mut state = self.state();
        let is_ended = state.is_ended;
        in_seconds(
            state
                .source(id)
                .map_or(vec![], |source| source.spans(is_ended)),
        )
    }

    pub fn buffered(&self) -> Vec<Range<f64>> {
        let state = self.state();
        let spans = state
            .active()
            .map(|stream| stream.spans(SMALL_GAP))
            .collect();
        in_seconds(common(spans, state.is_ended))
    }

    /// How much can be played from here without a break, in seconds. `None` if not even this place
    /// is there.
    pub fn ahead(&self, position: f64) -> Option<f64> {
        let state = self.state();
        let position = time(position);
        let spans = state.active().map(|stream| stream.spans(GAP)).collect();
        let spans = common(spans, state.is_ended);
        let span = spans
            .iter()
            .find(|span| span.start - GAP <= position && position <= span.end)?;
        Some(seconds(span.end - position))
    }

    pub fn seekable(&self) -> Vec<Range<f64>> {
        let (duration, live) = {
            let state = self.state();
            (state.duration, state.live.clone())
        };
        if duration.is_nan() {
            return vec![];
        }
        if duration.is_finite() {
            return vec![0. ..duration];
        }
        let buffered = self.buffered();
        let start = live.as_ref().map_or(0., |live| {
            buffered
                .first()
                .map_or(live.start, |first| first.start.min(live.start))
        });
        let ends = buffered
            .last()
            .into_iter()
            .chain(&live)
            .map(|span| span.end);
        ends.reduce(f64::max)
            .map(|end| start..end)
            .into_iter()
            .collect()
    }

    pub fn set_live(&self, live: Option<Range<f64>>) {
        self.change(|state| state.live = live);
    }

    pub fn duration(&self) -> f64 {
        self.state().duration
    }

    pub fn set_duration(&self, duration: f64) {
        self.change(|state| state.duration = duration);
    }

    /// The time of the last packet, and the end of the longest track.
    pub fn last_times(&self) -> (f64, f64) {
        let state = self.state();
        let streams = || state.sources.iter().flat_map(|source| &source.streams);
        let last_groups = streams().filter_map(|stream| stream.groups.values().next_back());
        let last = last_groups
            .flat_map(|group| &group.packets)
            .map(|packet| packet.time)
            .max();
        let ends =
            streams().filter_map(|stream| stream.spans(SMALL_GAP).last().map(|span| span.end));
        (last.map_or(0., seconds), ends.max().map_or(0., seconds))
    }

    /// Whether everything is there that will ever be.
    pub fn set_ended(&self, is_ended: bool) {
        self.change(|state| state.is_ended = is_ended);
    }
}

/// For the player.
impl Buffers {
    /// The end of the last picture and sound, if nothing more comes.
    pub fn end(&self) -> Option<Time> {
        let state = self.state();
        state.is_ended.then(|| time(state.duration))
    }

    pub fn close(&self) {
        self.change(|state| state.is_closed = true);
    }

    /// Whoever waits for data stops, until `go_on`.
    pub fn interrupt(&self) {
        self.change(|state| state.is_interrupted = true);
    }

    pub fn go_on(&self) {
        self.state().is_interrupted = false;
    }

    /// How many bytes are kept in memory.
    pub fn kept(&self) -> usize {
        self.state()
            .sources
            .iter()
            .map(|source| source.size().1)
            .sum()
    }
}

impl Demuxer for Buffers {
    fn next(&mut self, _: &mut dyn Input) -> Step<Event> {
        let mut state = self.state();
        loop {
            if state.is_closed || state.is_interrupted {
                return Err(Stop::Interrupted);
            }
            if let Some(event) = state.next() {
                return Ok(event);
            }
            state = self
                .0
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Works right away. If nothing is there at this time, `next` waits for it.
    fn seek(&mut self, time: Time, _: &mut dyn Input) -> Step<()> {
        let mut state = self.state();
        state.was_read = false;
        for stream in state.active_mut() {
            stream.reading = Reading {
                until: time,
                ..Reading::default()
            };
        }
        Ok(())
    }
}
