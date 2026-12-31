//! What the readers of the file formats have in common.
//!
//! They work on an [`Input`], which either waits for missing bytes, for a file that is still being
//! loaded, or says that they're missing, for data that a page hands over piece by piece. A reader
//! only moves on after a step succeeded, so a step can be tried again once there is more data.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::sound;

/// In nanoseconds on the timeline of the file.
pub type Time = i64;

pub const SECOND: Time = 1_000_000_000;

pub fn seconds(time: Time) -> f64 {
    time as f64 / SECOND as f64
}

/// Times that don't fit end up at the ends of the timeline.
pub fn from_seconds(seconds: f64) -> Time {
    ((seconds * SECOND as f64) as Time).clamp(-LONGEST, LONGEST)
}

/// Converts a number of ticks. The result is cut off at the ends of the timeline.
pub fn from_ticks(ticks: i64, ticks_per_second: u64) -> Time {
    let time = i128::from(ticks) * i128::from(SECOND) / i128::from(ticks_per_second.max(1));
    time.clamp(i128::from(-LONGEST), i128::from(LONGEST)) as Time
}

/// About 73 years. Sums of a few such times still fit.
pub const LONGEST: Time = i64::MAX / 4;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum Codec {
    Vp8,
    Vp9,
    Av1,
    H264,
    Opus,
    Vorbis,
    Aac,
    Mp3,
    Flac,
    /// Everything that only has to be passed on to Symphonia.
    Other,
}

impl Codec {
    pub fn is_video(self) -> bool {
        matches!(self, Self::Vp8 | Self::Vp9 | Self::Av1 | Self::H264)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Track {
    pub id: u32,
    pub codec: Codec,
    /// What the decoder needs before the first packet, as the file format stores it.
    pub setup: Vec<u8>,
    /// Zero for sound.
    pub width: u32,
    pub height: u32,
    /// Zero for pictures.
    pub rate: u32,
    pub channels: u32,
}

#[derive(Clone, PartialEq)]
pub struct Packet {
    pub track: u32,
    /// When it's shown.
    pub time: Time,
    /// When it's decoded, which is earlier if later pictures are needed for it.
    pub decode_time: Time,
    pub duration: Option<Time>,
    /// Whether decoding can start here.
    pub is_key: bool,
    pub data: Vec<u8>,
    /// The track as it is from here on. Only packets from a page have this, because another
    /// version can follow in the middle.
    pub setup: Option<Arc<Track>>,
}

impl fmt::Debug for Packet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Packet(track {}, {} s, {} bytes{})",
            self.track,
            seconds(self.time),
            self.data.len(),
            if self.is_key { ", key" } else { "" }
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Header {
    pub tracks: Vec<Track>,
    /// Not known for live streams.
    pub duration: Option<Time>,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// The start of a file, or of another version in data from a page.
    Header(Header),
    Packet(Packet),
    /// The start of a cluster or fragment.
    Segment,
    /// A page took this track away while it played.
    Gone(u32),
    /// A page adds something after the end.
    More,
    /// Something without a meaning for the player was passed.
    Nothing,
    /// The same, but the format doesn't even name it. Broken data often looks like this.
    Unknown,
    End,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// The bytes aren't there yet.
    NeedMore,
    /// The input was closed, or someone wants the reader to do something else.
    Interrupted,
    /// The file ends before what was asked for.
    TooShort,
    /// This was there, but not any more, and it can't be loaded again.
    LetGo,
    Broken(&'static str),
}

pub type Step<T> = Result<T, Stop>;

pub trait Input {
    /// The bytes from `start`, exactly `length` of them.
    fn read(&mut self, start: u64, length: usize) -> Step<Vec<u8>>;

    /// As many bytes from `start` as there are, up to `length`, but at least one unless the file
    /// ends there.
    fn read_some(&mut self, start: u64, length: usize) -> Step<Vec<u8>>;

    /// Whether any place in the file can be read without loading everything before it.
    fn can_jump(&self) -> bool;
}

pub trait Demuxer: Send {
    fn next(&mut self, input: &mut dyn Input) -> Step<Event>;

    /// Goes to the last place at or before this time where decoding can start.
    fn seek(&mut self, time: Time, input: &mut dyn Input) -> Step<()>;

    fn sound(&self, track: &Track) -> Option<sound::Decoder> {
        sound::Decoder::new(track)
    }
}

/// Bytes in memory, read from the start. Everything that is missing is an error.
pub struct Fields<'a>(pub &'a [u8]);

const CUT_OFF: Stop = Stop::Broken("an entry is cut off");

impl<'a> Fields<'a> {
    pub fn take(&mut self, length: usize) -> Step<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(CUT_OFF)?;
        self.0 = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Step<[u8; N]> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(CUT_OFF)?;
        self.0 = rest;
        Ok(*taken)
    }

    pub fn u8(&mut self) -> Step<u8> {
        self.array().map(u8::from_be_bytes)
    }

    pub fn u16(&mut self) -> Step<u16> {
        self.array().map(u16::from_be_bytes)
    }

    pub fn u32(&mut self) -> Step<u32> {
        self.array().map(u32::from_be_bytes)
    }

    pub fn u64(&mut self) -> Step<u64> {
        self.array().map(u64::from_be_bytes)
    }

    /// A number that has 64 bits in the newer version of an entry.
    pub fn u32_or_u64(&mut self, is_long: bool) -> Step<u64> {
        if is_long {
            self.u64()
        } else {
            self.u32().map(u64::from)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Data that a page hands over piece by piece, and files in tests.
#[derive(Default)]
pub struct Pieces {
    data: Vec<u8>,
    /// Where `data` starts, because what was read is let go.
    start: u64,
    pub is_complete: bool,
}

impl Pieces {
    pub fn push(&mut self, data: &[u8]) {
        self.data.extend_from_slice(data);
    }

    /// Nothing before this is needed any more.
    pub fn forget_before(&mut self, position: u64) {
        let unused = position
            .saturating_sub(self.start)
            .min(self.data.len() as u64);
        self.data.drain(..unused as usize);
        self.start += unused;
    }

    pub(crate) fn len(&self) -> usize {
        self.data.len()
    }

    /// Where the next data belongs.
    pub fn end(&self) -> u64 {
        self.start + self.data.len() as u64
    }

    fn from(&self, start: u64) -> Step<&[u8]> {
        let start = start
            .checked_sub(self.start)
            .ok_or(Stop::Broken("data from before is needed again"))?;
        Ok(self.data.get(start as usize..).unwrap_or(&[]))
    }

    fn missing(&self) -> Stop {
        if self.is_complete {
            Stop::TooShort
        } else {
            Stop::NeedMore
        }
    }
}

impl Input for Pieces {
    fn read(&mut self, start: u64, length: usize) -> Step<Vec<u8>> {
        match self.from(start)?.get(..length) {
            Some(data) => Ok(data.to_vec()),
            None => Err(self.missing()),
        }
    }

    fn read_some(&mut self, start: u64, length: usize) -> Step<Vec<u8>> {
        let data = self.from(start)?;
        if data.is_empty() && !self.is_complete {
            return Err(Stop::NeedMore);
        }
        Ok(data[..length.min(data.len())].to_vec())
    }

    fn can_jump(&self) -> bool {
        self.is_complete
    }
}
