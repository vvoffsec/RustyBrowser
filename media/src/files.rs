//! Finds out what kind of file something is. Files with only sound are read by Symphonia.

use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, PoisonError};

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioCodecParameters;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units;

use crate::bare::Bare;
use crate::demux::{
    Codec, Demuxer, Event, Header, Input, LONGEST, Packet, Step, Stop, Time, Track, from_seconds,
};
use crate::loading::Loading;
use crate::mp4::Mp4;
use crate::sound;
use crate::webm::Webm;

/// Starts to read a file.
pub fn open(loading: &mut Loading) -> Step<Box<dyn Demuxer>> {
    let start = loading.read(0, 12)?;
    Ok(match &start[..] {
        [0x1A, 0x45, 0xDF, 0xA3, ..] => Box::new(Webm::new()),
        [_, _, _, _, b'f', b't', b'y', b'p', ..]
        | [_, _, _, _, b'm', b'o', b'o', b'v', ..]
        | [_, _, _, _, b's', b't', b'y', b'p', ..] => Box::new(Mp4::new()),
        [0xFF, second, ..] if second & 0xF6 == 0xF0 => Box::new(Bare::new(false)),
        _ => Box::new(SoundFile::open(loading)?),
    })
}

struct SoundFile {
    reader: Box<dyn FormatReader>,
    track: u32,
    parameters: AudioCodecParameters,
    header: Option<Header>,
    source: Source,
}

/// Symphonia keeps its input, so this is shared with it.
#[derive(Clone)]
struct Source(Arc<Mutex<Position>>);

struct Position {
    loading: Loading,
    at: u64,
    /// Why reading stopped, because Symphonia only passes on that it did.
    stop: Option<Stop>,
}

impl Source {
    fn with<T>(&self, action: impl FnOnce(&mut Position) -> T) -> T {
        action(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn failure(&self, message: &'static str) -> Stop {
        self.with(|position| position.stop.take())
            .unwrap_or(Stop::Broken(message))
    }
}

impl Read for Source {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.with(|position| {
            match position.loading.read_some(position.at, buffer.len()) {
                Ok(data) => {
                    let (used, _) = buffer.split_at_mut(data.len());
                    used.copy_from_slice(&data);
                    position.at += data.len() as u64;
                    Ok(data.len())
                }
                Err(Stop::TooShort) => Ok(0),
                Err(stop) => {
                    position.stop = Some(stop);
                    // Symphonia would try again after `Interrupted`.
                    Err(io::ErrorKind::ConnectionAborted.into())
                }
            }
        })
    }
}

impl Seek for Source {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.with(|position| {
            let at = match to {
                SeekFrom::Start(at) => Some(at),
                SeekFrom::Current(change) => position.at.checked_add_signed(change),
                SeekFrom::End(change) => position
                    .loading
                    .size()
                    .and_then(|size| size.checked_add_signed(change)),
            };
            position.at = at.ok_or(io::ErrorKind::InvalidInput)?;
            Ok(position.at)
        })
    }
}

impl MediaSource for Source {
    fn is_seekable(&self) -> bool {
        self.with(|position| position.loading.size().is_some() && position.loading.can_jump())
    }

    fn byte_len(&self) -> Option<u64> {
        self.with(|position| position.loading.size())
    }
}

/// A broken file is an error, even if Symphonia didn't expect it.
pub fn guard<T>(action: impl FnOnce() -> T) -> Step<T> {
    catch_unwind(AssertUnwindSafe(action)).map_err(|_| Stop::Broken("the sound is broken"))
}

impl SoundFile {
    fn open(loading: &Loading) -> Step<Self> {
        const UNKNOWN: &str = "this kind of file isn't known";
        let position = Position {
            loading: loading.clone(),
            at: 0,
            stop: None,
        };
        let source = Source(Arc::new(Mutex::new(position)));
        let stream = MediaSourceStream::new(Box::new(source.clone()), Default::default());
        let probe = symphonia::default::get_probe();
        let (format, meta) = (FormatOptions::default(), MetadataOptions::default());
        let reader = guard(|| probe.probe(&Hint::new(), stream, format, meta))?
            .map_err(|_| source.failure(UNKNOWN))?;
        let track = reader
            .first_track_known_codec(TrackType::Audio)
            .ok_or(Stop::Broken(UNKNOWN))?;
        let Some(CodecParameters::Audio(parameters)) = track.codec_params.clone() else {
            return Err(Stop::Broken(UNKNOWN));
        };
        let duration = track
            .duration
            .zip(track.time_base)
            .and_then(|(duration, base)| base.calc_duration(duration))
            .map(time)
            .filter(|&duration| duration > 0);
        let track = track.id;
        let header = Header {
            tracks: vec![Track {
                id: track,
                codec: Codec::Other,
                setup: vec![],
                width: 0,
                height: 0,
                rate: parameters.sample_rate.unwrap_or(0),
                channels: 0,
            }],
            duration,
        };
        Ok(Self {
            reader,
            track,
            parameters,
            header: Some(header),
            source,
        })
    }
}

fn time(time: units::Time) -> Time {
    from_seconds(time.as_secs_f64()).min(LONGEST)
}

impl Demuxer for SoundFile {
    fn next(&mut self, _: &mut dyn Input) -> Step<Event> {
        if let Some(header) = self.header.take() {
            return Ok(Event::Header(header));
        }
        let packet = match guard(|| self.reader.next_packet())? {
            Ok(Some(packet)) => packet,
            Ok(None) => return Ok(Event::End),
            Err(Error::ResetRequired) => return Ok(Event::End),
            Err(_) => return Err(self.source.failure("the sound is broken")),
        };
        if packet.track_id != self.track {
            return Ok(Event::Nothing);
        }
        let base = self
            .reader
            .tracks()
            .iter()
            .find(|track| track.id == self.track);
        let base = base.and_then(|track| track.time_base);
        let base = base.ok_or(Stop::Broken("the sound has no times"))?;
        let start = time(base.calc_time_saturating(packet.pts));
        Ok(Event::Packet(Packet {
            track: self.track,
            time: start,
            decode_time: start,
            duration: base.calc_duration(packet.dur).map(time),
            is_key: true,
            data: packet.data.into(),
            setup: None,
        }))
    }

    fn seek(&mut self, target: Time, _: &mut dyn Input) -> Step<()> {
        let result = self.go_to(target);
        if !matches!(result, Err(Stop::Broken(_))) {
            return result;
        }
        // Without jumps, Symphonia can't go back. So it starts anew.
        let loading = self.source.with(|position| position.loading.clone());
        *self = Self {
            header: None,
            ..Self::open(&loading)?
        };
        self.go_to(target)
    }

    fn sound(&self, _: &Track) -> Option<sound::Decoder> {
        if self.parameters.codec == CODEC_ID_OPUS {
            return sound::Decoder::opus(self.parameters.extra_data.as_deref()?);
        }
        sound::Decoder::symphonia(&self.parameters)
    }
}

impl SoundFile {
    fn go_to(&mut self, target: Time) -> Step<()> {
        let time = units::Time::try_from_nanos_i128(target.max(0).into());
        let time = time.ok_or(Stop::Broken("this time can't be reached"))?;
        let to = SeekTo::Time {
            time,
            track_id: Some(self.track),
        };
        match guard(|| self.reader.seek(SeekMode::Accurate, to))? {
            Ok(_) => Ok(()),
            Err(_) => Err(self.source.failure("this time can't be reached")),
        }
    }
}
