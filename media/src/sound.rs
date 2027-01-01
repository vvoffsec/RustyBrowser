//! Turns the packets of a sound track into samples: stereo, at the rate of the speakers.

use opus_pure::{MAX_PACKET_SAMPLES, OpusDecoder};
use serde::{Deserialize, Serialize};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_VORBIS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration, Timestamp};

use crate::decoders::Remote;
use crate::demux::{Codec, Track};
use crate::files::guard;

/// Surround sound with height has at most this many.
pub(crate) const MOST_CHANNELS: usize = 16;

/// Samples of a packet, one after the other for each channel.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Samples {
    pub values: Vec<f32>,
    pub channels: usize,
    pub rate: u32,
}

impl Samples {
    /// Broken files and another process can say anything.
    pub fn is_valid(&self) -> bool {
        (1..=MOST_CHANNELS).contains(&self.channels) && (1000..=400_000).contains(&self.rate)
    }
}

pub enum Decoder {
    /// Runs in the decoder process.
    Remote(Remote),
    Opus {
        decoder: Box<OpusDecoder>,
        channels: usize,
        gain: f32,
        early: usize,
    },
    Symphonia(Box<dyn AudioDecoder>),
}

const OPUS_RATE: u32 = 48_000;

impl Decoder {
    pub fn new(track: &Track) -> Option<Self> {
        let (codec, setup) = match track.codec {
            Codec::Opus => return Self::opus(&track.setup),
            Codec::Vorbis => (CODEC_ID_VORBIS, track.setup.clone()),
            Codec::Flac => (CODEC_ID_FLAC, track.setup.clone()),
            Codec::Mp3 => (CODEC_ID_MP3, vec![]),
            #[cfg(target_os = "linux")]
            Codec::Aac => {
                use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
                (CODEC_ID_AAC, track.setup.clone())
            }
            #[cfg(not(target_os = "linux"))]
            Codec::Aac => return Remote::open(track).map(Self::Remote),
            _ => return None,
        };
        let mut parameters = AudioCodecParameters::new();
        parameters.for_codec(codec);
        if track.rate > 0 {
            parameters.with_sample_rate(track.rate);
        }
        if !setup.is_empty() {
            parameters.with_extra_data(setup.into());
        }
        Self::symphonia(&parameters)
    }

    pub fn symphonia(parameters: &AudioCodecParameters) -> Option<Self> {
        let options = AudioDecoderOptions::default();
        let codecs = symphonia::default::get_codecs();
        let decoder = guard(|| codecs.make_audio_decoder(parameters, &options)).ok()?;
        decoder.ok().map(Self::Symphonia)
    }

    pub fn opus(head: &[u8]) -> Option<Self> {
        let head: &[u8; 11] = head.strip_prefix(b"OpusHead")?.first_chunk()?;
        let &[
            _,
            channels,
            early,
            more_early,
            _,
            _,
            _,
            _,
            gain,
            more_gain,
            _,
        ] = head;
        let channels = usize::from(channels);
        // More channels are divided into several streams.
        if !(1..=2).contains(&channels) {
            return None;
        }
        Some(Self::Opus {
            decoder: Box::new(OpusDecoder::new(OPUS_RATE as i32, channels).ok()?),
            channels,
            gain: 10_f32.powf(f32::from(i16::from_le_bytes([gain, more_gain])) / (20. * 256.)),
            early: u16::from_le_bytes([early, more_early]).into(),
        })
    }

    /// How many samples at the start of a file only prepare the decoder, if the times of its packets
    /// don't say so.
    pub fn early(&self) -> usize {
        match self {
            Self::Opus { early, .. } => *early,
            _ => 0,
        }
    }

    /// `None` means that this packet is broken. The next one may still work.
    pub fn decode(&mut self, data: &[u8]) -> Option<Samples> {
        match self {
            Self::Remote(remote) => remote.decode_sound(data),
            Self::Opus {
                decoder,
                channels,
                gain,
                ..
            } => {
                let mut values = vec![0.; MAX_PACKET_SAMPLES * *channels];
                let frames = decoder.decode(data, MAX_PACKET_SAMPLES, &mut values).ok()?;
                values.truncate(frames * *channels);
                values.iter_mut().for_each(|value| *value *= *gain);
                Some(Samples {
                    values,
                    channels: *channels,
                    rate: OPUS_RATE,
                })
            }
            Self::Symphonia(decoder) => {
                let packet = PacketRef::new(0, Timestamp::new(0), Duration::new(0), data);
                let decode = || {
                    let decoded = match decoder.decode_ref(&packet) {
                        Ok(decoded) => decoded,
                        Err(Error::ResetRequired) => {
                            decoder.reset();
                            return None;
                        }
                        Err(_) => return None,
                    };
                    let mut samples = Samples {
                        values: vec![],
                        channels: decoded.spec().channels().count(),
                        rate: decoded.spec().rate(),
                    };
                    if !samples.is_valid() {
                        return None;
                    }
                    decoded.copy_to_vec_interleaved(&mut samples.values);
                    Some(samples)
                };
                guard(decode).ok()?
            }
        }
    }

    /// Whether nothing can be decoded any more.
    pub fn is_gone(&self) -> bool {
        matches!(self, Self::Remote(remote) if remote.is_gone)
    }

    pub fn reset(&mut self) {
        match self {
            Self::Remote(remote) => remote.reset(),
            Self::Opus { decoder, .. } => {
                let _ = decoder.reset_state();
            }
            Self::Symphonia(decoder) => decoder.reset(),
        }
    }
}

/// Turns any number of channels into two.
fn stereo(samples: &Samples) -> Vec<[f32; 2]> {
    /// How loud the middle and the sides are in both ears, as in ITU-R BS.775.
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let sum = |frame: &[f32]| match *frame {
        [both] => [both; 2],
        [left, right] => [left, right],
        [left, right, middle] => [left + HALF * middle, right + HALF * middle],
        [left, right, back_left, back_right] => {
            [left + HALF * back_left, right + HALF * back_right]
        }
        // The fourth of six or more is only for the deepest sounds.
        [left, right, middle, _, back_left, back_right, ..] => [
            (left + HALF * (middle + back_left)) / 2.,
            (right + HALF * (middle + back_right)) / 2.,
        ],
        [left, right, middle, back_left, back_right] => [
            (left + HALF * (middle + back_left)) / 2.,
            (right + HALF * (middle + back_right)) / 2.,
        ],
        [] => [0.; 2],
    };
    samples
        .values
        .chunks_exact(samples.channels.max(1))
        .map(sum)
        .collect()
}

/// Changes the rate of samples, with a filter that keeps out tones which the new rate can't have.
#[derive(Clone)]
struct Resampler {
    from: u32,
    to: u32,
    /// Weights of the filter, for `PHASES` places between two samples.
    weights: Vec<[f32; TAPS]>,
    /// The last samples, which the next ones still need.
    history: Vec<[f32; 2]>,
    /// Where the next sample is taken from `history`, in parts of `to`.
    position: u64,
}

const TAPS: usize = 32;
const PHASES: usize = 256;

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        // Relative to half of the old rate.
        let cutoff = (f64::from(to) / f64::from(from)).min(1.) * 0.95;
        let weights = (0..=PHASES)
            .map(|phase| {
                let shift = phase as f64 / PHASES as f64;
                let mut weights = std::array::from_fn(|tap| {
                    let x = tap as f64 - (TAPS / 2 - 1) as f64 - shift;
                    let sinc = if x == 0. {
                        1.
                    } else {
                        let angle = std::f64::consts::PI * x * cutoff;
                        angle.sin() / angle
                    };
                    let window = (std::f64::consts::PI * x / TAPS as f64).cos().powi(2);
                    (sinc * window) as f32
                });
                let sum: f32 = weights.iter().sum();
                weights.iter_mut().for_each(|weight| *weight /= sum);
                weights
            })
            .collect();
        Self {
            from,
            to,
            weights,
            history: vec![[0.; 2]; TAPS / 2 - 1],
            position: 0,
        }
    }

    fn convert(&mut self, samples: &[[f32; 2]]) -> Vec<[f32; 2]> {
        self.history.extend_from_slice(samples);
        let (from, to) = (u64::from(self.from), u64::from(self.to));
        let mut converted =
            Vec::with_capacity(samples.len() * self.to as usize / self.from as usize + 1);
        loop {
            let start = (self.position / to) as usize;
            let Some(window) = self.history.get(start..start + TAPS) else {
                break;
            };
            let phase = (self.position % to) as f32 / to as f32 * PHASES as f32;
            let (low, share) = (phase as usize, phase.fract());
            let (first, second) = (&self.weights[low], &self.weights[(low + 1).min(PHASES)]);
            let mut sum = [0.; 2];
            for ((sample, first), second) in window.iter().zip(first).zip(second) {
                let weight = first + (second - first) * share;
                sum[0] += sample[0] * weight;
                sum[1] += sample[1] * weight;
            }
            converted.push(sum);
            self.position += from;
        }
        let used = ((self.position / to) as usize).min(self.history.len());
        self.history.drain(..used);
        self.position -= used as u64 * to;
        converted
    }
}

/// Splits a whole sound into its channels, and changes its rate.
pub fn channels_at(samples: &Samples, rate: u32) -> Vec<Vec<f32>> {
    let channel = |index: usize| samples.values.iter().skip(index).step_by(samples.channels);
    if samples.rate == rate {
        return (0..samples.channels)
            .map(|index| channel(index).copied().collect())
            .collect();
    }
    let frames = samples.values.len() / samples.channels;
    let length = (frames as u64 * u64::from(rate)).div_ceil(u64::from(samples.rate)) as usize;
    let resampler = Resampler::new(samples.rate, rate);
    let mut channels = vec![];
    for index in (0..samples.channels).step_by(2) {
        // Two at a time. The filter needs something after the end.
        let second = channel((index + 1).min(samples.channels - 1));
        let mut pair: Vec<_> = channel(index).zip(second).map(|(&a, &b)| [a, b]).collect();
        pair.resize(frames + TAPS, [0.; 2]);
        let mut pair = resampler.clone().convert(&pair);
        pair.resize(length, [0.; 2]);
        for side in 0..(samples.channels - index).min(2) {
            channels.push(pair.iter().map(|frame| frame[side]).collect());
        }
    }
    channels
}

/// Converts what a decoder gives out for the speakers.
pub struct Converter {
    to: u32,
    resampler: Option<Resampler>,
}

impl Converter {
    pub fn new(to: u32) -> Self {
        Self {
            to,
            resampler: None,
        }
    }

    pub fn convert(&mut self, samples: &Samples) -> Vec<[f32; 2]> {
        let stereo = stereo(samples);
        if samples.rate == self.to {
            self.resampler = None;
            return stereo;
        }
        if self
            .resampler
            .as_ref()
            .is_none_or(|resampler| resampler.from != samples.rate)
        {
            self.resampler = Some(Resampler::new(samples.rate, self.to));
        }
        self.resampler
            .as_mut()
            .map_or(stereo.clone(), |resampler| resampler.convert(&stereo))
    }
}

/// Makes sound faster or slower without changing how high it is: short pieces of it overlap by more
/// or less, each at the place nearby where it fits best (WSOLA).
pub struct Stretcher {
    /// What came in and is still needed.
    input: Vec<[f32; 2]>,
    /// Where the next piece would start, in `input`.
    position: f64,
    /// The end of the last piece, which fades into the next one.
    tail: Vec<[f32; 2]>,
    overlap: usize,
    search: usize,
}

impl Stretcher {
    pub fn new(rate: u32) -> Self {
        let samples = |milliseconds: u32| (rate * milliseconds / 1000) as usize;
        Self {
            input: vec![],
            position: 0.,
            tail: vec![],
            overlap: samples(12).max(1),
            search: samples(8).max(1),
        }
    }

    pub fn stretch(&mut self, samples: &[[f32; 2]], speed: f64) -> Vec<[f32; 2]> {
        self.input.extend_from_slice(samples);
        // Each piece gives out this many samples, and ends with an overlap of the same length.
        let piece = self.overlap * 4;
        let mut output = vec![];
        loop {
            let start = self.position as usize;
            if start + self.search + piece + self.overlap > self.input.len() {
                break;
            }
            let start = start + self.best_shift(start);
            let mut chunk = self.input[start..start + piece].to_vec();
            for (at, (new, old)) in chunk.iter_mut().zip(&self.tail).enumerate() {
                let share = at as f32 / self.overlap as f32;
                new[0] = new[0] * share + old[0] * (1. - share);
                new[1] = new[1] * share + old[1] * (1. - share);
            }
            output.append(&mut chunk);
            self.tail.clear();
            self.tail
                .extend_from_slice(&self.input[start + piece..start + piece + self.overlap]);
            self.position += piece as f64 * speed;
        }
        let used = (self.position as usize).min(self.input.len());
        self.input.drain(..used);
        self.position -= used as f64;
        output
    }

    fn best_shift(&self, start: usize) -> usize {
        if self.tail.is_empty() {
            return 0;
        }
        let likeness = |shift: usize| {
            let candidate = &self.input[start + shift..];
            let (mut product, mut energy) = (0., 1e-9);
            // Every fourth sample is enough to compare them.
            for (new, old) in candidate.iter().zip(&self.tail).step_by(4) {
                let (new, old) = (new[0] + new[1], old[0] + old[1]);
                product += new * old;
                energy += new * new;
            }
            product / f32::sqrt(energy)
        };
        (0..self.search)
            .step_by(2)
            .max_by(|&first, &second| likeness(first).total_cmp(&likeness(second)))
            .unwrap_or(0)
    }

    pub fn reset(&mut self) {
        self.input.clear();
        self.tail.clear();
        self.position = 0.;
    }
}
