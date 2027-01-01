//! The decoders that belong to the system, for the formats that are still patented: H.264 and AAC.
//!
//! These are large libraries in C, and what they read comes from a website. So this only runs in a
//! decoder process, which is locked down like a page process. See [`crate::decoders`].

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
pub(crate) mod windows;

#[cfg(target_os = "linux")]
use linux as this_system;
#[cfg(target_os = "macos")]
use macos as this_system;
#[cfg(windows)]
use windows as this_system;

use serde::{Deserialize, Serialize};

use crate::demux::{Codec, Time, Track};
use crate::pictures::Broken;
use crate::sound::Samples;

/// A decoded picture: all of the brightness, then both planes for color with half the width and
/// height, rounded up. There's nothing between the rows.
#[derive(Debug, Deserialize, Serialize)]
pub struct Frame {
    pub time: Time,
    pub width: u32,
    pub height: u32,
    pub planes: Vec<u8>,
    pub colors: Colors,
    pub is_full_range: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum Colors {
    /// Not said, so the size decides, as in other browsers.
    Unknown,
    Bt601,
    Bt709,
    Bt2020,
}

pub trait Pictures {
    /// Takes a packet as it is in an MP4 file, and gives back the pictures that are ready, in the
    /// order in which they are shown.
    fn decode(&mut self, data: &[u8], time: Time) -> Result<Vec<Frame>, Broken>;

    /// Gives back the pictures that are left at the end.
    fn finish(&mut self) -> Vec<Frame>;

    /// Forgets everything, because another part of the video follows.
    fn reset(&mut self);
}

pub trait Sound {
    fn decode(&mut self, data: &[u8]) -> Option<Samples>;
    fn reset(&mut self);
}

pub enum Decoder {
    Pictures(Box<dyn Pictures>),
    Sound(Box<dyn Sound>),
}

/// Has to run before the process is locked down, for what can't be loaded after that.
pub fn prepare() {
    this_system::prepare();
}

/// `track.setup` is what an MP4 file has in `avcC` for H.264, and the AudioSpecificConfig for AAC.
pub fn open(track: &Track) -> Option<Decoder> {
    match track.codec {
        Codec::H264 => this_system::pictures(track).map(Decoder::Pictures),
        Codec::Aac => this_system::sound(track).map(Decoder::Sound),
        _ => None,
    }
}
