//! Reads WebM and Matroska files.
//!
//! A file is a tree of elements. This reads it as one flat list: `Segment` and `Cluster` are
//! entered, and all others are read or skipped as a whole. So it doesn't matter where a cluster
//! ends, which live streams don't say.

use crate::demux::{
    Codec, Demuxer, Event, Header, Input, LONGEST, Packet, SECOND, Step, Stop, Time, Track,
};
use std::collections::VecDeque;

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const DEFAULT_DURATION: u32 = 0x23_E383;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const REFERENCE_BLOCK: u32 = 0xFB;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
/// Tags, chapters, attachments, padding, checksums, and in clusters the silent tracks, the position,
/// the size of the last cluster and encrypted blocks.
const PASSED: [u32; 9] = [
    0x1254_C367,
    0x1043_A770,
    0x1941_A469,
    0xEC,
    0xBF,
    0x5854,
    0xA7,
    0xAB,
    0xAF,
];

/// In bytes. Nothing that is read as a whole gets near this in real files.
const LARGEST: u64 = 64 << 20;
const MOST_TRACKS: usize = 64;
const MOST_PLACES: usize = 1_000_000;

#[derive(Default)]
pub struct Webm {
    position: u64,
    /// Where the positions that the file mentions count from.
    segment: u64,
    /// Nanoseconds in a tick.
    scale: i64,
    duration: Option<Time>,
    tracks: Vec<(Track, Option<Time>)>,
    cluster_time: i64,
    /// Where the cluster ends, as far as it's known. Zero outside of clusters.
    cluster_end: u64,
    /// Where the list of places to seek to is.
    cues: Option<u64>,
    /// Places to seek to, in order: from the file's list, or where clusters were seen.
    places: Vec<(Time, u64)>,
    has_cues: bool,
    /// Packets that shared a block with the one before.
    waiting: VecDeque<Packet>,
}

struct Element {
    id: u32,
    /// Not known for some elements of live streams.
    size: Option<u64>,
    /// Where the content starts.
    start: u64,
}

impl Webm {
    pub fn new() -> Self {
        Self {
            scale: 1_000_000,
            ..Self::default()
        }
    }

    fn element(&self, input: &mut dyn Input) -> Step<Option<Element>> {
        let data = input.read_some(self.position, 12)?;
        if data.is_empty() {
            return Ok(None);
        }
        let mut rest = &data[..];
        let header = id(&mut rest).and_then(|id| Ok((id, size(&mut rest)?)));
        let (id, size) = match header {
            Ok(header) => header,
            // Either more is on its way, or the file ends here.
            Err(Stop::Broken(CUT)) if data.len() < 12 => {
                input.read(self.position, data.len() + 1)?;
                return self.element(input);
            }
            Err(stop) => return Err(stop),
        };
        let start = self.position + (data.len() - rest.len()) as u64;
        Ok(Some(Element { id, size, start }))
    }

    fn content(&self, element: &Element, input: &mut dyn Input) -> Step<Vec<u8>> {
        let size = element.size.filter(|&size| size <= LARGEST);
        let size = size.ok_or(Stop::Broken("an element is too large"))?;
        input.read(element.start, size as usize)
    }

    fn time(&self, ticks: i64) -> Time {
        ticks.saturating_mul(self.scale).clamp(-LONGEST, LONGEST)
    }

    fn info(&mut self, content: &[u8]) -> Step<()> {
        let mut ticks = None;
        for child in Children(content) {
            match child? {
                (TIMESTAMP_SCALE, value) => {
                    self.scale = i64::try_from(unsigned(value)).unwrap_or(0).max(1);
                }
                (DURATION, value) => ticks = Some(float(value)),
                _ => {}
            }
        }
        self.duration = ticks
            .filter(|ticks| ticks.is_finite() && *ticks > 0.)
            .map(|ticks| ((ticks * self.scale as f64) as Time).min(LONGEST));
        Ok(())
    }

    fn track(content: &[u8]) -> Step<Option<(Track, Option<Time>)>> {
        let mut track = Track {
            id: 0,
            codec: Codec::Other,
            setup: vec![],
            width: 0,
            height: 0,
            rate: 0,
            channels: 0,
        };
        let mut frame_duration = None;
        let mut codec = None;
        for child in Children(content) {
            match child? {
                (TRACK_NUMBER, value) => {
                    track.id = u32::try_from(unsigned(value))
                        .map_err(|_| Stop::Broken("a track has a very large number"))?;
                }
                (CODEC_ID, value) => {
                    codec = match value.split(|&byte| byte == 0).next().unwrap_or(&[]) {
                        b"V_VP8" => Some(Codec::Vp8),
                        b"V_VP9" => Some(Codec::Vp9),
                        b"V_AV1" => Some(Codec::Av1),
                        b"V_MPEG4/ISO/AVC" => Some(Codec::H264),
                        b"A_OPUS" => Some(Codec::Opus),
                        b"A_VORBIS" => Some(Codec::Vorbis),
                        b"A_FLAC" => Some(Codec::Flac),
                        b"A_MPEG/L3" => Some(Codec::Mp3),
                        id if id.starts_with(b"A_AAC") => Some(Codec::Aac),
                        _ => None,
                    }
                }
                (CODEC_PRIVATE, value) => track.setup = value.to_vec(),
                (DEFAULT_DURATION, value) => {
                    frame_duration = i64::try_from(unsigned(value))
                        .ok()
                        .filter(|&duration| duration > 0 && duration < 10 * SECOND);
                }
                // Packed or encrypted.
                (CONTENT_ENCODINGS, _) => return Ok(None),
                (VIDEO, value) => {
                    for child in Children(value) {
                        match child? {
                            (PIXEL_WIDTH, value) => track.width = small(value),
                            (PIXEL_HEIGHT, value) => track.height = small(value),
                            _ => {}
                        }
                    }
                }
                (AUDIO, value) => {
                    track.rate = 8000;
                    track.channels = 1;
                    for child in Children(value) {
                        match child? {
                            (SAMPLING_FREQUENCY, value) => track.rate = float(value) as u32,
                            (CHANNELS, value) => track.channels = small(value),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(codec) = codec else { return Ok(None) };
        track.codec = codec;
        let setup = match codec {
            Codec::Vorbis => vorbis_headers(&track.setup),
            Codec::Flac => stream_info(&track.setup),
            _ => Some(track.setup),
        };
        track.setup = setup.ok_or(Stop::Broken("a header of the sound is missing"))?;
        Ok(Some((track, frame_duration)))
    }

    fn header(&mut self, content: &[u8]) -> Step<Event> {
        self.tracks.clear();
        for child in Children(content) {
            if let (TRACK_ENTRY, value) = child?
                && let Some(track) = Self::track(value)?
                && self.tracks.len() < MOST_TRACKS
            {
                self.tracks.push(track);
            }
        }
        Ok(Event::Header(Header {
            tracks: self.tracks.iter().map(|(track, _)| track.clone()).collect(),
            duration: self.duration,
        }))
    }

    fn seek_head(&mut self, content: &[u8]) -> Step<()> {
        for child in Children(content) {
            let (SEEK, entry) = child? else { continue };
            let (mut id, mut position) = (0, 0);
            for child in Children(entry) {
                match child? {
                    (SEEK_ID, value) => id = unsigned(value),
                    (SEEK_POSITION, value) => position = unsigned(value),
                    _ => {}
                }
            }
            if id == u64::from(CUES) {
                self.cues = self.segment.checked_add(position);
            }
        }
        Ok(())
    }

    fn read_cues(&mut self, content: &[u8]) -> Step<()> {
        let mut places = vec![];
        for child in Children(content) {
            let (CUE_POINT, point) = child? else { continue };
            let (mut ticks, mut position) = (0, None);
            for child in Children(point) {
                match child? {
                    (CUE_TIME, value) => ticks = i64::try_from(unsigned(value)).unwrap_or(i64::MAX),
                    (CUE_TRACK_POSITIONS, value) => {
                        for child in Children(value) {
                            if let (CUE_CLUSTER_POSITION, value) = child? {
                                position = self.segment.checked_add(unsigned(value));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(position) = position
                && places.len() < MOST_PLACES
            {
                places.push((self.time(ticks), position));
            }
        }
        if !places.is_empty() {
            places.sort_unstable();
            self.places = places;
            self.has_cues = true;
        }
        Ok(())
    }

    fn block(
        &mut self,
        content: &[u8],
        is_key: Option<bool>,
        duration: Option<i64>,
    ) -> Step<Event> {
        let mut rest = content;
        let number = size(&mut rest)?.unwrap_or(0);
        let Some((&[high, low, flags], data)) = rest.split_first_chunk() else {
            return Err(Stop::Broken(CUT));
        };
        let Some((track, frame_duration)) = self
            .tracks
            .iter()
            .find(|(track, _)| u64::from(track.id) == number)
        else {
            return Ok(Event::Nothing);
        };
        let ticks = self
            .cluster_time
            .saturating_add(i16::from_be_bytes([high, low]).into());
        let start = self.time(ticks);
        let frames = laced(data, (flags >> 1) & 3)?;
        let duration = duration
            .map(|ticks| self.time(ticks) / frames.len() as i64)
            .or(*frame_duration);
        let is_key = is_key.unwrap_or(flags & 0x80 != 0) || !track.codec.is_video();
        for (index, data) in frames.into_iter().enumerate() {
            let time = start
                + duration
                    .unwrap_or(0)
                    .saturating_mul(index as i64)
                    .min(LONGEST);
            self.waiting.push_back(Packet {
                track: track.id,
                time,
                decode_time: time,
                duration,
                is_key,
                data: data.to_vec(),
                setup: None,
            });
        }
        Ok(self
            .waiting
            .pop_front()
            .map_or(Event::Nothing, Event::Packet))
    }

    fn block_group(&mut self, content: &[u8]) -> Step<Event> {
        let (mut block, mut duration, mut is_key) = (None, None, true);
        for child in Children(content) {
            match child? {
                (BLOCK, value) => block = Some(value),
                (BLOCK_DURATION, value) => duration = i64::try_from(unsigned(value)).ok(),
                (REFERENCE_BLOCK, _) => is_key = false,
                _ => {}
            }
        }
        match block {
            Some(block) => self.block(block, Some(is_key), duration),
            None => Ok(Event::Nothing),
        }
    }

    /// Where the next step reads from. Nothing before it is needed any more, except to seek.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Whether the rest of a cluster is still missing.
    pub fn is_in_segment(&self) -> bool {
        self.position < self.cluster_end
    }

    /// Another header or cluster follows here.
    pub fn restart(&mut self, position: u64) {
        self.position = position;
        self.cluster_end = 0;
        self.waiting.clear();
    }
}

impl Demuxer for Webm {
    fn next(&mut self, input: &mut dyn Input) -> Step<Event> {
        if let Some(packet) = self.waiting.pop_front() {
            return Ok(Event::Packet(packet));
        }
        let Some(element) = self.element(input)? else {
            return Ok(Event::End);
        };
        let mut end = element
            .size
            .and_then(|size| element.start.checked_add(size));
        let mut event = Event::Nothing;
        match element.id {
            SEGMENT => {
                self.segment = element.start;
                end = Some(element.start);
            }
            CLUSTER => {
                self.cluster_time = 0;
                self.cluster_end = end.unwrap_or(u64::MAX);
                end = Some(element.start);
                event = Event::Segment;
            }
            INFO => self.info(&self.content(&element, input)?)?,
            TRACKS => event = self.header(&self.content(&element, input)?)?,
            SEEK_HEAD => self.seek_head(&self.content(&element, input)?)?,
            CUES => self.read_cues(&self.content(&element, input)?)?,
            TIMESTAMP => {
                let ticks = unsigned(&self.content(&element, input)?);
                self.cluster_time = i64::try_from(ticks).unwrap_or(i64::MAX);
                let place = (self.time(self.cluster_time), self.position);
                if !self.has_cues
                    && self.places.len() < MOST_PLACES
                    && self.places.last().is_none_or(|last| *last < place)
                {
                    self.places.push(place);
                }
            }
            SIMPLE_BLOCK => event = self.block(&self.content(&element, input)?, None, None)?,
            BLOCK_GROUP => event = self.block_group(&self.content(&element, input)?)?,
            EBML => {
                // Another version follows in data from a page.
                self.places.clear();
                self.has_cues = false;
                self.cluster_end = 0;
            }
            id if PASSED.contains(&id) => {}
            _ => event = Event::Unknown,
        }
        self.position = end.ok_or(Stop::Broken("an element without a size"))?;
        Ok(event)
    }

    fn seek(&mut self, time: Time, input: &mut dyn Input) -> Step<()> {
        if let Some(cues) = self.cues
            && !self.has_cues
            && input.can_jump()
        {
            let before = std::mem::replace(&mut self.position, cues);
            let read = self.element(input).and_then(|element| match element {
                Some(element) if element.id == CUES => {
                    let content = self.content(&element, input)?;
                    self.read_cues(&content)
                }
                _ => Ok(()),
            });
            self.position = before;
            // A file with a broken list can still be played.
            if matches!(read, Err(Stop::Interrupted | Stop::NeedMore)) {
                return read;
            }
            self.cues = None;
        }
        let place = self.places.partition_point(|(place, _)| *place <= time);
        self.position = match place
            .checked_sub(1)
            .or(Some(0))
            .and_then(|at| self.places.get(at))
        {
            Some((_, position)) => *position,
            None => self.segment,
        };
        self.waiting.clear();
        Ok(())
    }
}

const CUT: &str = "an element is cut off";

fn id(data: &mut &[u8]) -> Step<u32> {
    let first = *data.first().ok_or(Stop::Broken(CUT))?;
    let length = first.leading_zeros() as usize + 1;
    if length > 4 {
        return Err(Stop::Broken("this isn't an element"));
    }
    let (id, rest) = data.split_at_checked(length).ok_or(Stop::Broken(CUT))?;
    *data = rest;
    Ok(id.iter().fold(0, |id, &byte| (id << 8) | u32::from(byte)))
}

/// `None` means that the size isn't known.
fn size(data: &mut &[u8]) -> Step<Option<u64>> {
    let first = *data.first().ok_or(Stop::Broken(CUT))?;
    let length = first.leading_zeros() as usize + 1;
    if length > 8 {
        return Err(Stop::Broken("this isn't a size"));
    }
    let (number, rest) = data.split_at_checked(length).ok_or(Stop::Broken(CUT))?;
    *data = rest;
    let largest = (1 << (7 * length)) - 1;
    let number = number
        .iter()
        .fold(0, |number, &byte| (number << 8) | u64::from(byte))
        & largest;
    Ok((number != largest).then_some(number))
}

/// The elements inside of one that was read as a whole.
struct Children<'a>(&'a [u8]);

impl<'a> Iterator for Children<'a> {
    type Item = Step<(u32, &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let mut child = || {
            let id = id(&mut self.0)?;
            let size = size(&mut self.0)?.ok_or(Stop::Broken("an element without a size"))?;
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            let (content, rest) = self.0.split_at_checked(size).ok_or(Stop::Broken(CUT))?;
            self.0 = rest;
            Ok((id, content))
        };
        let child = child();
        if child.is_err() {
            self.0 = &[];
        }
        Some(child)
    }
}

fn unsigned(value: &[u8]) -> u64 {
    value
        .iter()
        .fold(0, |number, &byte| (number << 8) | u64::from(byte))
}

fn small(value: &[u8]) -> u32 {
    u32::try_from(unsigned(value)).unwrap_or(0)
}

fn float(value: &[u8]) -> f64 {
    match *value {
        [a, b, c, d] => f32::from_be_bytes([a, b, c, d]).into(),
        [a, b, c, d, e, f, g, h] => f64::from_be_bytes([a, b, c, d, e, f, g, h]),
        _ => 0.,
    }
}

/// Divides a block into its frames.
fn laced(data: &[u8], lacing: u8) -> Step<Vec<&[u8]>> {
    if lacing == 0 {
        return Ok(vec![data]);
    }
    let (&count, mut rest) = data.split_first().ok_or(Stop::Broken(CUT))?;
    let count = usize::from(count) + 1;
    let mut sizes = Vec::with_capacity(count);
    match lacing {
        // Xiph: bytes that add up, until one isn't 255.
        1 => {
            for _ in 1..count {
                let mut size = 0;
                loop {
                    let (&byte, after) = rest.split_first().ok_or(Stop::Broken(CUT))?;
                    rest = after;
                    size += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
                sizes.push(size);
            }
        }
        // EBML: the first size, and then the differences.
        3 => {
            let mut last = 0_i64;
            for index in 1..count {
                let before = rest.len();
                let number = size(&mut rest)?.unwrap_or(0) as i64;
                let middle = (1 << (7 * (before - rest.len()) - 1)) - 1;
                // Neither of these two is negative, so only the sum can be too large.
                let change = number - middle;
                last = if index == 1 {
                    Some(number)
                } else {
                    last.checked_add(change)
                }
                .ok_or(Stop::Broken(CUT))?;
                sizes.push(usize::try_from(last).map_err(|_| Stop::Broken(CUT))?);
            }
        }
        _ => sizes = vec![rest.len() / count; count - 1],
    }
    let mut frames = Vec::with_capacity(count);
    for size in sizes {
        let (frame, after) = rest.split_at_checked(size).ok_or(Stop::Broken(CUT))?;
        frames.push(frame);
        rest = after;
    }
    frames.push(rest);
    Ok(frames)
}

/// WebM files have all three headers of Vorbis in one entry. The decoder needs the first and the
/// third.
fn vorbis_headers(setup: &[u8]) -> Option<Vec<u8>> {
    let (&count, mut rest) = setup.split_first()?;
    let mut sizes = vec![];
    for _ in 0..count {
        let mut size = 0;
        loop {
            let (&byte, after) = rest.split_first()?;
            rest = after;
            size += usize::from(byte);
            if byte != 255 {
                break;
            }
        }
        sizes.push(size);
    }
    let [first, second] = sizes[..] else {
        return None;
    };
    let (first, rest) = rest.split_at_checked(first)?;
    let (_, third) = rest.split_at_checked(second)?;
    Some([first, third].concat())
}

/// The first entry in the header of a FLAC file, without the file's own marks before it.
fn stream_info(setup: &[u8]) -> Option<Vec<u8>> {
    let setup = setup.strip_prefix(b"fLaC").unwrap_or(setup);
    Some(setup.get(4..38)?.to_vec())
}
