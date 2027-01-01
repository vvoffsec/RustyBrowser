//! Records live tracks, for pages that want a file of them: WebM with VP8 and Opus. Nobody has to pay
//! for these, and every browser plays them.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use log::warn;
use opus_pure::{Application, MAX_PACKET_BYTES, OpusEncoder};
use servo_media::streams::MediaStreamType;
use vp8_decoder::Picture;
use vp8_encoder::{Encoder, EncoderConfig};
use yuv::{
    BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    bgra_to_yuv420,
};

use crate::files::guard;
use crate::kinds;
use crate::live::{Frame, Listener, Track};
use crate::sounds::RATE;

/// Whether files of such a type can be made. An empty one leaves the choice to this.
pub fn can_make(kind: &str) -> bool {
    if kind.trim().is_empty() {
        return true;
    }
    let (container, codecs) = kinds::parts(kind);
    let known: &[&str] = match container.as_str() {
        "audio/webm" => &["opus"],
        "video/webm" => &["opus", "vp8", "vp8.0"],
        _ => return false,
    };
    codecs.is_none_or(|codecs| {
        let mut codecs = codecs.split(',');
        codecs.all(|codec| known.contains(&codec.trim().to_ascii_lowercase().as_str()))
    })
}

/// In bits per second.
#[derive(Clone, Copy)]
pub struct Rates {
    pub sound: u32,
    pub pictures: u32,
}

impl Rates {
    /// As far as the encoders can do it.
    pub fn new(sound: Option<u32>, pictures: Option<u32>) -> Self {
        Self {
            sound: sound.unwrap_or(128_000).clamp(6_000, 510_000),
            pictures: pictures.unwrap_or(2_500_000).clamp(50_000, 50_000_000),
        }
    }
}

/// A part of the file.
pub struct Part {
    pub data: Vec<u8>,
    /// From when on, counted from the start of the recording.
    pub start: Duration,
    /// Nothing comes after it.
    pub is_last: bool,
    /// It ends because something went wrong.
    pub is_broken: bool,
}

/// If sound comes later than this, there was none in between.
const GAP: Duration = Duration::from_millis(500);
/// The encoder has to be that late before sound is lost.
const MOST_SOUND: usize = 30 * RATE as usize;
/// How often it looks at least whether anybody still wants the recording.
const PATIENCE: Duration = Duration::from_secs(1);

fn samples_in(time: Duration) -> u64 {
    (time.as_micros() * u128::from(RATE) / 1_000_000) as u64
}

/// What has come from the tracks and the page, and waits for the encoder.
struct Inbox {
    waiting: Mutex<Waiting>,
    change: Condvar,
}

struct Waiting {
    /// How long it has recorded until the last pause, and when that ended. None during one.
    recorded: Duration,
    since: Option<Instant>,
    /// Each piece with the number of its first sample.
    sound: Vec<(u64, Vec<[f32; 2]>)>,
    next_sample: u64,
    /// Only the last one. If the encoder is too slow for all of them, the others are left out.
    picture: Option<(Duration, Frame)>,
    /// How many tracks still go on.
    alive: usize,
    is_stopped: bool,
    wants_part: bool,
}

impl Waiting {
    fn now(&self) -> Duration {
        self.recorded + self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

impl Inbox {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, action: impl FnOnce(&mut Waiting)) {
        action(&mut self.waiting());
        self.change.notify_one();
    }
}

impl Listener for Inbox {
    fn hear(&self, sound: &[[f32; 2]]) {
        self.change(|waiting| {
            let all: usize = waiting.sound.iter().map(|(_, piece)| piece.len()).sum();
            if waiting.since.is_none() || all > MOST_SOUND {
                return;
            }
            let begin = samples_in(waiting.now()).saturating_sub(sound.len() as u64);
            // The first piece says when the sound began.
            if waiting.next_sample == 0 || begin > waiting.next_sample + samples_in(GAP) {
                waiting.next_sample = begin;
            }
            waiting.sound.push((waiting.next_sample, sound.to_vec()));
            waiting.next_sample += sound.len() as u64;
        });
    }

    fn see(&self, picture: &Frame) {
        self.change(|waiting| {
            if waiting.since.is_some() {
                waiting.picture = Some((waiting.now(), picture.clone()));
            }
        });
    }

    fn end(&self) {
        self.change(|waiting| waiting.alive = waiting.alive.saturating_sub(1));
    }
}

/// Goes on until it's stopped, or until all of its tracks have ended.
pub struct Recording(Arc<Inbox>);

impl Recording {
    /// Records the first track of each kind. `give` gets each part of the file, every `slice` or when
    /// the page asks for it. Now and then it gets nothing, and it always says whether to go on.
    ///
    /// None if nothing can be recorded.
    pub fn start(
        tracks: impl IntoIterator<Item = Arc<Track>>,
        rates: Rates,
        slice: Option<Duration>,
        give: impl FnMut(Option<Part>) -> bool + Send + 'static,
    ) -> Option<Self> {
        let (mut sound, mut pictures) = (None, None);
        for track in tracks.into_iter().filter(|track| !track.has_stopped()) {
            let first = match track.kind() {
                MediaStreamType::Audio => &mut sound,
                MediaStreamType::Video => &mut pictures,
            };
            first.get_or_insert(track);
        }
        let inbox = Arc::new(Inbox {
            waiting: Mutex::new(Waiting {
                recorded: Duration::ZERO,
                since: Some(Instant::now()),
                sound: vec![],
                next_sample: 0,
                picture: None,
                alive: usize::from(sound.is_some()) + usize::from(pictures.is_some()),
                is_stopped: false,
                wants_part: false,
            }),
            change: Condvar::new(),
        });
        let sound_encoder = match &sound {
            Some(_) => Some(SoundEncoder::new(rates.sound)?),
            None => None,
        };
        let recorder = Recorder {
            file: File::new(sound.is_some(), pictures.is_some()),
            sound: sound_encoder,
            pictures: None,
            rate: rates.pictures,
        };
        let for_thread = inbox.clone();
        let run = move || recorder.run(&for_thread, slice, give);
        let is_empty = sound.is_none() && pictures.is_none();
        if is_empty || thread::Builder::new().spawn(run).is_err() {
            return None;
        }
        for track in [sound, pictures].into_iter().flatten() {
            let listener: Weak<Inbox> = Arc::downgrade(&inbox);
            track.lead_to(listener);
        }
        Some(Self(inbox))
    }

    pub fn pause(&self) {
        self.0.change(|waiting| {
            waiting.recorded = waiting.now();
            waiting.since = None;
        });
    }

    pub fn resume(&self) {
        self.0.change(|waiting| {
            waiting.since.get_or_insert_with(Instant::now);
        });
    }

    pub fn ask_for_part(&self) {
        self.0.change(|waiting| waiting.wants_part = true);
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.0.change(|waiting| waiting.is_stopped = true);
    }
}

struct Recorder {
    file: File,
    sound: Option<SoundEncoder>,
    /// From the first picture on.
    pictures: Option<PictureEncoder>,
    rate: u32,
}

impl Recorder {
    fn run(
        mut self,
        inbox: &Inbox,
        slice: Option<Duration>,
        mut give: impl FnMut(Option<Part>) -> bool,
    ) {
        let mut last = Duration::ZERO;
        loop {
            let (now, sound, picture, is_last, wants_part);
            {
                let waiting = inbox.waiting();
                let is_idle = |waiting: &mut Waiting| {
                    waiting.sound.is_empty()
                        && waiting.picture.is_none()
                        && waiting.alive > 0
                        && !waiting.is_stopped
                        && !waiting.wants_part
                };
                let (mut waiting, _) = (inbox.change)
                    .wait_timeout_while(waiting, PATIENCE, is_idle)
                    .unwrap_or_else(PoisonError::into_inner);
                now = waiting.now();
                sound = std::mem::take(&mut waiting.sound);
                picture = waiting.picture.take();
                is_last = waiting.is_stopped || waiting.alive == 0;
                wants_part = std::mem::take(&mut waiting.wants_part);
            }
            let encoded = guard(|| self.encode(sound, picture, is_last))
                .ok()
                .flatten();
            let is_broken = encoded.is_none();
            let is_last = is_last || is_broken;
            let is_due = slice.is_some_and(|slice| now.saturating_sub(last) >= slice);
            let part = (is_last || wants_part || is_due).then(|| Part {
                data: self.file.take(is_last),
                start: std::mem::replace(&mut last, now),
                is_last,
                is_broken,
            });
            if !give(part) || is_last {
                return;
            }
        }
    }

    /// None if something went wrong.
    fn encode(
        &mut self,
        sound: Vec<(u64, Vec<[f32; 2]>)>,
        picture: Option<(Duration, Frame)>,
        is_last: bool,
    ) -> Option<()> {
        if let Some(encoder) = &mut self.sound {
            for (start, piece) in sound {
                encoder.encode(start, &piece, &mut self.file)?;
            }
            if is_last {
                encoder.finish(&mut self.file)?;
            }
        }
        if let Some((time, frame)) = picture {
            let size = (frame.width, frame.height);
            // Later pictures can have another size.
            if self.pictures.as_ref().is_none_or(|it| it.size() != size) {
                self.pictures = Some(PictureEncoder::new(size, self.rate)?);
            }
            (self.pictures.as_mut()?).encode(time, &frame, &mut self.file)?;
        }
        Some(())
    }
}

/// 20 milliseconds.
const SAMPLES_IN_PACKET: usize = RATE as usize / 50;

struct SoundEncoder {
    encoder: OpusEncoder,
    /// Samples that don't fill a packet yet, and the number of the first one.
    rest: Vec<[f32; 2]>,
    start: u64,
}

impl SoundEncoder {
    fn new(rate: u32) -> Option<Self> {
        let mut encoder = OpusEncoder::new(RATE as i32, 2, Application::Audio).ok()?;
        encoder.bitrate_bps = rate as i32;
        Some(Self {
            encoder,
            rest: vec![],
            start: 0,
        })
    }

    fn encode(&mut self, start: u64, sound: &[[f32; 2]], file: &mut File) -> Option<()> {
        if start != self.start + self.rest.len() as u64 {
            self.fill_packet(file)?;
            self.start = start;
        }
        self.rest.extend_from_slice(sound);
        while let Some((packet, rest)) = self.rest.split_at_checked(SAMPLES_IN_PACKET) {
            let mut data = vec![0; MAX_PACKET_BYTES];
            let encoded =
                (self.encoder).encode(packet.as_flattened(), SAMPLES_IN_PACKET, &mut data);
            data.truncate(log(encoded)?);
            file.add(
                SOUND,
                Duration::from_micros(self.start * 1_000_000 / u64::from(RATE)),
                true,
                data,
            );
            self.start += SAMPLES_IN_PACKET as u64;
            self.rest = rest.to_vec();
        }
        Some(())
    }

    /// With silence.
    fn fill_packet(&mut self, file: &mut File) -> Option<()> {
        if self.rest.is_empty() {
            return Some(());
        }
        let end = self.start + self.rest.len() as u64;
        let silence = vec![[0.; 2]; SAMPLES_IN_PACKET - self.rest.len()];
        self.encode(end, &silence, file)
    }

    fn finish(&mut self, file: &mut File) -> Option<()> {
        // The last samples come out of the encoder that much later.
        let end = self.start + self.rest.len() as u64;
        self.encode(end, &[[0.; 2]; EARLY], file)?;
        self.fill_packet(file)
    }
}

fn log<T, E: std::fmt::Display>(result: Result<T, E>) -> Option<T> {
    result
        .inspect_err(|error| warn!("This can't be recorded: {error}"))
        .ok()
}

struct PictureEncoder(Encoder);

/// More pictures than this only get a larger file.
const PICTURES_PER_SECOND: u32 = 30;
/// Players can only jump to pictures that are complete.
const COMPLETE_EVERY: u32 = 100;

impl PictureEncoder {
    fn new((width, height): (u32, u32), rate: u32) -> Option<Self> {
        let config = EncoderConfig::new(width, height, PICTURES_PER_SECOND, rate);
        let config = config.with_keyframe_interval(Some(COMPLETE_EVERY));
        log(Encoder::new(config)).map(Self)
    }

    fn size(&self) -> (u32, u32) {
        let config = self.0.config();
        (config.width, config.height)
    }

    fn encode(&mut self, time: Duration, frame: &Frame, file: &mut File) -> Option<()> {
        let (width, height) = self.size();
        let (y_stride, uv_stride) = (width, width.div_ceil(2));
        let plane = |stride, rows| BufferStoreMut::Owned(vec![0; (stride * rows) as usize]);
        let mut planes = YuvPlanarImageMut {
            y_plane: plane(y_stride, height),
            y_stride,
            u_plane: plane(uv_stride, height.div_ceil(2)),
            u_stride: uv_stride,
            v_plane: plane(uv_stride, height.div_ceil(2)),
            v_stride: uv_stride,
            width,
            height,
        };
        let (range, matrix) = (YuvRange::Limited, YuvStandardMatrix::Bt601);
        let mode = YuvConversionMode::Balanced;
        log(bgra_to_yuv420(
            &mut planes,
            &frame.pixels,
            width * 4,
            range,
            matrix,
            mode,
        ))?;
        let picture = Picture {
            width,
            height,
            y: planes.y_plane.borrow(),
            u: planes.u_plane.borrow(),
            v: planes.v_plane.borrow(),
            y_stride: y_stride as usize,
            uv_stride: uv_stride as usize,
        };
        // Nothing if it would take too many bytes.
        if let Some(encoded) = log(self.0.encode(&picture, false))? {
            file.size.get_or_insert((width, height));
            file.add(PICTURES, time, encoded.keyframe, encoded.data);
        }
        Some(())
    }
}

const SOUND: u8 = 1;
const PICTURES: u8 = 2;
/// How many samples at the start only prepare the decoder.
const EARLY: usize = 312;
/// How long a cluster can be. Its blocks say when they are in 16 bits.
const LONGEST_CLUSTER: Duration = Duration::from_secs(5);
/// How long a block waits for earlier ones of the other track.
const MOST_WAITING: Duration = Duration::from_secs(1);

/// An encoded piece of a track.
struct Block {
    track: u8,
    time: Duration,
    is_complete: bool,
    data: Vec<u8>,
}

/// A WebM file that grows at its end only, as RFC 9559 describes it.
struct File {
    has_sound: bool,
    has_pictures: bool,
    /// Of the first picture.
    size: Option<(u32, u32)>,
    has_head: bool,
    done: Vec<u8>,
    /// By their times. The tracks take turns, but sound comes a little later than pictures.
    waiting: VecDeque<Block>,
    /// Of the last block of each track.
    sound_until: Duration,
    pictures_until: Duration,
    /// Of the last one that doesn't wait any more.
    written: Duration,
    /// The blocks of the last cluster, and when it starts.
    cluster: Option<(Duration, Vec<u8>)>,
}

fn element(id: u32, content: &[u8]) -> Vec<u8> {
    let id = id.to_be_bytes().into_iter().skip_while(|byte| *byte == 0);
    // A length in 8 bytes, where the first one says so.
    let size = (content.len() as u64 | 1 << 56).to_be_bytes();
    id.chain(size).chain(content.iter().copied()).collect()
}

fn number(id: u32, value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

impl File {
    fn new(has_sound: bool, has_pictures: bool) -> Self {
        Self {
            has_sound,
            has_pictures,
            size: None,
            has_head: false,
            done: vec![],
            waiting: VecDeque::new(),
            sound_until: Duration::ZERO,
            pictures_until: Duration::ZERO,
            written: Duration::ZERO,
            cluster: None,
        }
    }

    fn head(&self) -> Vec<u8> {
        let head = [
            number(0x4286, 1),
            number(0x42f7, 1),
            number(0x42f2, 4),
            number(0x42f3, 8),
            element(0x4282, b"webm"),
            number(0x4287, 4),
            number(0x4285, 2),
        ];
        let about = [
            // All times are in milliseconds.
            number(0x2a_d7b1, 1_000_000),
            element(0x4d80, b"RustyBrowser"),
            element(0x5741, b"RustyBrowser"),
        ];
        let track = |number_of_track: u8, kind, codec: &[u8], rest: Vec<u8>| {
            let parts = [
                number(0xd7, number_of_track.into()),
                number(0x73c5, number_of_track.into()),
                number(0x83, kind),
                number(0x9c, 0),
                element(0x86, codec),
                rest,
            ];
            element(0xae, &parts.concat())
        };
        let mut tracks = vec![];
        if self.has_sound {
            let mut setup = b"OpusHead\x01\x02".to_vec();
            setup.extend((EARLY as u16).to_le_bytes());
            setup.extend(RATE.to_le_bytes());
            setup.extend([0; 3]);
            let about = [element(0xb5, &(RATE as f32).to_be_bytes()), number(0x9f, 2)];
            let rest = [
                element(0x63a2, &setup),
                number(0x56aa, EARLY as u64 * 1_000_000_000 / u64::from(RATE)),
                number(0x56bb, 80_000_000),
                element(0xe1, &about.concat()),
            ];
            tracks.extend(track(SOUND, 2, b"A_OPUS", rest.concat()));
        }
        if let Some((width, height)) = self.size {
            let about = [number(0xb0, width.into()), number(0xba, height.into())];
            tracks.extend(track(PICTURES, 1, b"V_VP8", element(0xe0, &about.concat())));
        }
        let mut file = element(0x1a45_dfa3, &head.concat());
        // The segment, whose end isn't known.
        file.extend([0x18, 0x53, 0x80, 0x67, 0x01]);
        file.extend([0xff; 7]);
        file.extend(element(0x1549_a966, &about.concat()));
        file.extend(element(0x1654_ae6b, &tracks));
        file
    }

    fn add(&mut self, track: u8, time: Duration, is_complete: bool, data: Vec<u8>) {
        // Times never go back, so what comes too late moves.
        let time = time.max(self.written);
        if track == SOUND {
            self.sound_until = self.sound_until.max(time);
        } else {
            self.pictures_until = self.pictures_until.max(time);
        }
        let place = self.waiting.partition_point(|block| block.time <= time);
        self.waiting.insert(
            place,
            Block {
                track,
                time,
                is_complete,
                data,
            },
        );
        let last = self.sound_until.max(self.pictures_until);
        let until = if self.has_sound && self.has_pictures {
            let both = self.sound_until.min(self.pictures_until);
            both.max(last.saturating_sub(MOST_WAITING))
        } else {
            last
        };
        self.write_until(until);
    }

    fn write_until(&mut self, time: Duration) {
        while let Some(block) = self.waiting.pop_front_if(|block| block.time <= time) {
            self.write(&block);
        }
    }

    fn write(&mut self, block: &Block) {
        let &Block {
            track,
            time,
            is_complete,
            ref data,
        } = block;
        self.written = time;
        let is_over = self.cluster.as_ref().is_some_and(|(start, _)| {
            time >= *start + LONGEST_CLUSTER || (track == PICTURES && is_complete)
        });
        if is_over {
            self.end_cluster();
        }
        let (start, blocks) = self.cluster.get_or_insert_with(|| (time, vec![]));
        let after = time.as_millis() as i64 - start.as_millis() as i64;
        let [high, low] = (after as i16).to_be_bytes();
        let head = [0x80 | track, high, low, u8::from(is_complete) << 7];
        blocks.extend(element(0xa3, &[&head, &data[..]].concat()));
    }

    fn end_cluster(&mut self) {
        if let Some((start, blocks)) = self.cluster.take() {
            let time = number(0xe7, start.as_millis() as u64);
            self.done
                .extend(element(0x1f43_b675, &[time, blocks].concat()));
        }
    }

    /// What is done so far and wasn't taken yet, without what still waits. Nothing before the first picture, because the head of
    /// the file says how large it is.
    fn take(&mut self, is_last: bool) -> Vec<u8> {
        if is_last {
            self.write_until(Duration::MAX);
        }
        if !self.has_head {
            if self.has_pictures && self.size.is_none() && !is_last {
                return vec![];
            }
            self.has_head = true;
            self.done.splice(..0, self.head());
        }
        self.end_cluster();
        std::mem::take(&mut self.done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::{Demuxer, Event, Pieces, SECOND};
    use crate::webm::Webm;

    /// Who takes them can be very slow.
    #[test]
    fn what_comes_far_too_late_keeps_the_order() {
        let mut file = File::new(true, true);
        file.size = Some((2, 2));
        for (track, time) in [
            (PICTURES, 0),
            (PICTURES, 40_000),
            (SOUND, 1000),
            (SOUND, 500),
            (SOUND, 41_000),
            (SOUND, 2000),
        ] {
            let is_complete = track == SOUND;
            file.add(track, Duration::from_millis(time), is_complete, vec![1]);
        }
        let mut pieces = Pieces::default();
        pieces.push(&file.take(true));
        pieces.is_complete = true;
        let (mut webm, mut times) = (Webm::new(), vec![]);
        loop {
            match webm.next(&mut pieces).unwrap() {
                Event::Packet(packet) => times.push(packet.time * 1000 / SECOND),
                Event::End => break,
                _ => {}
            }
        }
        assert_eq!(times, [0, 1000, 1000, 40_000, 40_000, 41_000]);
    }
}
