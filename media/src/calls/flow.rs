//! The sound and the pictures of a call. Each track has a thread of its own that encodes or decodes it,
//! so that neither the network nor the page waits for that.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use log::warn;
use opus_pure::{Application, MAX_PACKET_BYTES, MAX_PACKET_SAMPLES, OpusDecoder, OpusEncoder};
use servo_media::streams::MediaStreamType;
use str0m::media::{Frequency, MediaData, MediaTime};
use vp8_encoder::{Encoder, EncoderConfig};

use super::lock;
use crate::live::{Frame, Listener, Source, Track};
use crate::pictures::{PlanarFrame, Vp8};
use crate::sounds::RATE;

/// What goes through one part of a call, as both sides have agreed.
pub struct Flow {
    pub mid: String,
    pub sends: Option<Sending>,
    pub receives: Option<Arc<Source>>,
}

pub struct Sending {
    pub track: Arc<Track>,
    /// In bits per second, if the page has set a limit.
    pub most: Option<u32>,
    /// By how much pictures get smaller.
    pub scale: f64,
}

/// 20 milliseconds.
const SAMPLES_IN_PACKET: usize = RATE as usize / 50;
/// In bits per second, for a voice.
const SOUND_RATE: u32 = 32_000;
/// More isn't visible in calls.
const MOST_PICTURE_RATE: u32 = 2_500_000;
const LEAST_PICTURE_RATE: u32 = 50_000;
const PICTURES_PER_SECOND: u32 = 30;
/// How much sound can wait for its thread.
const MOST_SOUNDS: usize = 50;
/// For a while, so that a busy computer doesn't need complete pictures all the time.
const MOST_CODED: usize = 60;

/// All times of a call count from here. They say how sound and pictures belong together.
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// How a track has to be sent now.
struct Orders {
    rate: u32,
    scale: f64,
    /// The other side can't go on without one.
    wants_complete: bool,
    /// The other side can hear it.
    is_open: bool,
    count: Count,
}

/// What has gone through a track so far.
#[derive(Clone, Copy, Default)]
pub struct Count {
    pub pictures: u32,
    /// Of the last picture.
    pub size: (u32, u32),
    /// How loud it was last, from 0 to 1.
    pub loudness: f32,
    /// How many pieces never came.
    pub lost: u64,
}

impl Count {
    fn hear(&mut self, sound: impl Iterator<Item = f32>) {
        let loudest = sound.map(f32::abs).fold(0., f32::max).min(1.);
        // It sinks slowly, so that a look in between two words doesn't see silence.
        self.loudness = loudest.max(self.loudness * 0.8);
    }

    fn see(&mut self, size: (u32, u32)) {
        self.pictures += 1;
        self.size = size;
    }
}

enum Piece {
    Sound(Vec<[f32; 2]>),
    Picture(Frame),
}

/// Hears one track, until the page sends another one in its place.
struct Feed {
    pieces: SyncSender<Piece>,
    orders: Arc<Mutex<Orders>>,
}

impl Feed {
    fn push(&self, piece: impl FnOnce() -> Piece) {
        // What comes while the thread is busy gets lost, so that nothing is late.
        if lock(&self.orders).is_open {
            let _ = self.pieces.try_send(piece());
        }
    }
}

impl Listener for Feed {
    fn hear(&self, sound: &[[f32; 2]]) {
        self.push(|| Piece::Sound(sound.to_vec()));
    }

    fn see(&self, picture: &Frame) {
        self.push(|| Piece::Picture(picture.clone()));
    }
}

/// Sends tracks in one part of a call. Its thread ends with it.
pub struct Sender {
    feed: Arc<Feed>,
    track: Arc<Track>,
    most: Option<u32>,
}

impl Sender {
    /// `write` gets what is encoded.
    pub fn new(
        sending: &Sending,
        is_open: bool,
        write: impl Fn(MediaTime, Vec<u8>) + Send + 'static,
    ) -> Self {
        let is_sound = sending.track.kind() == MediaStreamType::Audio;
        let (pieces, inbox) = sync_channel(if is_sound { MOST_SOUNDS } else { 1 });
        let orders = Arc::new(Mutex::new(Orders {
            rate: if is_sound {
                SOUND_RATE
            } else {
                LEAST_PICTURE_RATE
            },
            scale: sending.scale,
            wants_complete: false,
            is_open,
            count: Count::default(),
        }));
        let feed = Feed {
            pieces,
            orders: orders.clone(),
        };
        let run = move || {
            if is_sound {
                encode_sound(&inbox, &orders, write);
            } else {
                encode_pictures(&inbox, &orders, write);
            }
        };
        start(run);
        let sender = Self {
            feed: Arc::new(feed),
            track: sending.track.clone(),
            most: sending.most,
        };
        sender.listen();
        sender
    }

    fn listen(&self) {
        let feed: Weak<Feed> = Arc::downgrade(&self.feed);
        self.track.lead_to(feed);
    }

    pub fn change(&mut self, sending: &Sending) {
        lock(&self.feed.orders).scale = sending.scale;
        self.most = sending.most;
        if self.track.id() != sending.track.id() {
            self.track = sending.track.clone();
            self.feed = Arc::new(Feed {
                pieces: self.feed.pieces.clone(),
                orders: self.feed.orders.clone(),
            });
            self.listen();
        }
    }

    pub fn open(&self) {
        lock(&self.feed.orders).is_open = true;
    }

    /// The other side needs a picture that doesn't build on earlier ones.
    pub fn complete(&self) {
        lock(&self.feed.orders).wants_complete = true;
    }

    pub fn count(&self) -> Count {
        lock(&self.feed.orders).count
    }

    /// In bits per second.
    pub fn rate(&self) -> u32 {
        lock(&self.feed.orders).rate
    }

    fn is_sound(&self) -> bool {
        self.track.kind() == MediaStreamType::Audio
    }

    /// In bits per second, if the way to the other side is wide enough.
    fn wanted(&self) -> u32 {
        let usual = if self.is_sound() {
            SOUND_RATE
        } else {
            MOST_PICTURE_RATE
        };
        self.most.map_or(usual, |most| most.min(usual))
    }
}

/// Divides what the way to the other side can carry, and returns how much would be good.
pub fn share<'a>(senders: impl Iterator<Item = &'a Sender>, available: u32) -> u32 {
    let (sounds, pictures): (Vec<_>, Vec<_>) = senders.partition(|sender| sender.is_sound());
    for sender in &sounds {
        lock(&sender.feed.orders).rate = sender.wanted();
    }
    let sound: u32 = sounds.iter().map(|sender| sender.wanted()).sum();
    // Some is left for what belongs to each packet.
    let rest = (available / 10 * 9).saturating_sub(sound);
    for sender in &pictures {
        let rate = rest / pictures.len() as u32;
        lock(&sender.feed.orders).rate = rate.min(sender.wanted()).max(LEAST_PICTURE_RATE);
    }
    pictures
        .iter()
        .map(|it| it.wanted())
        .fold(sound, u32::saturating_add)
}

fn start(run: impl FnOnce() + Send + 'static) {
    if let Err(error) = thread::Builder::new().spawn(run) {
        warn!("A track of a call can't be used: {error}");
    }
}

fn encode_sound(
    inbox: &Receiver<Piece>,
    orders: &Mutex<Orders>,
    write: impl Fn(MediaTime, Vec<u8>),
) {
    // One channel, as in other browsers.
    let Ok(mut encoder) = OpusEncoder::new(RATE as i32, 1, Application::Voip) else {
        return;
    };
    // So that the other side can repair a few lost packets with those after them.
    encoder.use_inband_fec = true;
    encoder.packet_loss_perc = 10;
    let mut waiting: Vec<f32> = vec![];
    let mut time = 0;
    for piece in inbox {
        let Piece::Sound(sound) = piece else {
            continue;
        };
        let now = (START.elapsed().as_millis() * u128::from(RATE) / 1000) as u64;
        // It didn't come for a while, or it has only begun.
        if now.saturating_sub(time) > u64::from(RATE) / 5 {
            waiting.clear();
            time = now;
        }
        waiting.extend(sound.iter().map(|[left, right]| (left + right) / 2.));
        encoder.bitrate_bps = lock(orders).rate as i32;
        let (packets, rest) = waiting.as_chunks::<SAMPLES_IN_PACKET>();
        for packet in packets {
            lock(orders).count.hear(packet.iter().copied());
            let mut data = vec![0; MAX_PACKET_BYTES];
            match encoder.encode(packet, SAMPLES_IN_PACKET, &mut data) {
                Ok(length) => {
                    data.truncate(length);
                    write(MediaTime::new(time, Frequency::FORTY_EIGHT_KHZ), data);
                }
                Err(error) => warn!("The sound of a call can't be sent: {error}"),
            }
            time += SAMPLES_IN_PACKET as u64;
        }
        waiting = rest.to_vec();
    }
}

/// How much smaller pictures get so that they still look good at that rate. It doesn't change back and
/// forth because of little.
fn fit(pixels: f64, rate: u32, old: f64) -> f64 {
    /// What a second of a picture takes, for each of its pixels.
    const BITS: f64 = 1.2;
    let sizes = [1., 0.75, 0.5];
    let fits = |size: &f64| {
        let more = if *size > old { 1.3 } else { 1. };
        pixels * size * size * BITS * more <= f64::from(rate)
    };
    sizes.into_iter().find(fits).unwrap_or(0.25)
}

fn encode_pictures(
    inbox: &Receiver<Piece>,
    orders: &Mutex<Orders>,
    write: impl Fn(MediaTime, Vec<u8>),
) {
    let mut encoder: Option<Encoder> = None;
    let mut size = 1.;
    let mut last = None;
    for piece in inbox {
        let Piece::Picture(frame) = piece else {
            continue;
        };
        let now = START.elapsed();
        // Some cameras are faster.
        if last.is_some_and(|last| now.saturating_sub(last) < Duration::from_millis(25)) {
            continue;
        }
        last = Some(now);
        let (rate, scale, wants_complete) = {
            let orders = &mut *lock(orders);
            let wants_complete = std::mem::take(&mut orders.wants_complete);
            (orders.rate, orders.scale, wants_complete)
        };
        let pixels = f64::from(frame.width) * f64::from(frame.height) / (scale * scale);
        size = fit(pixels, rate, size);
        let side = |length: u32| (f64::from(length) * size / scale).round().max(16.) as u32;
        let (width, height) = (side(frame.width), side(frame.height));
        let config = encoder.as_ref().map(|encoder| encoder.config());
        if config.is_none_or(|old| (old.width, old.height) != (width, height)) {
            let config = EncoderConfig::new(width, height, PICTURES_PER_SECOND, rate);
            encoder = Encoder::new(config)
                .inspect_err(|error| warn!("The pictures of a call can't be sent: {error}"))
                .ok();
        }
        let (Some(encoder), Some(mut planes)) = (&mut encoder, PlanarFrame::new(&frame)) else {
            continue;
        };
        if (width, height) != (frame.width, frame.height) {
            planes = planes.scale((width, height));
        }
        encoder.set_rates(rate, PICTURES_PER_SECOND);
        match encoder.encode(&planes.picture(), wants_complete) {
            Ok(Some(encoded)) => {
                lock(orders).count.see((width, height));
                let time = now.as_micros() * 90 / 1000;
                write(MediaTime::from_90khz(time as u64), encoded.data);
            }
            // It would take too many bytes now.
            Ok(None) if wants_complete => lock(orders).wants_complete = true,
            Ok(None) => {}
            Err(error) => warn!("A picture of a call can't be sent: {error}"),
        }
    }
}

struct Coded {
    data: Arc<[u8]>,
    /// In samples. Only for sound.
    time: u64,
    /// Nothing between it and the last one was lost.
    is_next: bool,
    is_complete: bool,
}

/// Gives what comes in one part of a call to the page. Its thread ends with it.
pub struct Ear {
    source: Arc<Source>,
    coded: SyncSender<Coded>,
    has_lost: bool,
    pub has_begun: bool,
    count: Arc<Mutex<Count>>,
    /// The number of the last packet.
    last: Option<u64>,
}

impl Ear {
    /// `ask` wants a complete picture from the other side.
    pub fn new(source: &Arc<Source>, ask: impl Fn() + Send + 'static) -> Self {
        let (coded, inbox) = sync_channel(MOST_CODED);
        let target = source.clone();
        let count = Arc::new(Mutex::new(Count::default()));
        let counted = count.clone();
        start(move || match target.kind() {
            MediaStreamType::Audio => decode_sound(&inbox, &target, &counted),
            MediaStreamType::Video => decode_pictures(&inbox, &target, &counted, ask),
        });
        Self {
            source: source.clone(),
            coded,
            has_lost: false,
            has_begun: false,
            count,
            last: None,
        }
    }

    pub fn count(&self) -> Count {
        *lock(&self.count)
    }

    pub fn is_for(&self, source: &Arc<Source>) -> bool {
        Arc::ptr_eq(&self.source, source)
    }

    pub fn push(&mut self, data: &MediaData) {
        let (first, last) = (**data.seq_range.start(), **data.seq_range.end());
        if let Some(before) = self.last.replace(last) {
            lock(&self.count).lost += first.saturating_sub(before + 1);
        }
        let coded = Coded {
            data: data.data.clone(),
            time: data.time.rebase(Frequency::FORTY_EIGHT_KHZ).numer(),
            is_next: data.contiguous && !self.has_lost,
            is_complete: data.is_keyframe(),
        };
        self.has_lost = self.coded.try_send(coded).is_err();
    }
}

fn decode_sound(inbox: &Receiver<Coded>, source: &Source, count: &Mutex<Count>) {
    /// How much is made up in place of what was lost. After more of it, there is silence.
    const MOST_MADE_UP: u64 = RATE as u64 / 10;
    /// 2.5 milliseconds, the smallest length of a packet.
    const STEP: u64 = RATE as u64 / 400;

    let Ok(mut decoder) = OpusDecoder::new(RATE as i32, 2) else {
        return;
    };
    let mut next = None;
    for coded in inbox {
        let mut sound = vec![];
        let mut add = |result: opus_pure::Result<usize>, samples: &[f32]| {
            let count = result.unwrap_or(0);
            sound.extend_from_slice(&samples.as_chunks().0[..count]);
            count as u64
        };
        let mut samples = vec![0.; 2 * MAX_PACKET_SAMPLES];
        let missing = next.map_or(0, |next| coded.time.saturating_sub(next));
        if !coded.is_next && missing <= MOST_MADE_UP && missing.is_multiple_of(STEP) {
            // A packet also has a rough copy of the one before it.
            let copied = missing.min(SAMPLES_IN_PACKET as u64);
            if missing > copied {
                let result = decoder.decode(&[], (missing - copied) as usize, &mut samples);
                add(result, &samples);
            }
            if copied > 0 {
                let result = decoder.decode_fec(&coded.data, copied as usize, &mut samples);
                add(result, &samples);
            }
        }
        let result = decoder.decode(&coded.data, MAX_PACKET_SAMPLES, &mut samples);
        next = Some(coded.time + add(result, &samples));
        lock(count).hear(sound.iter().flatten().copied());
        source.push_sound(&sound);
    }
}

fn decode_pictures(inbox: &Receiver<Coded>, source: &Source, count: &Mutex<Count>, ask: impl Fn()) {
    /// How long the other side has for a complete picture.
    const PATIENCE: Duration = Duration::from_millis(500);

    let mut decoder = Vp8::default();
    let mut is_lost = true;
    let mut asked: Option<Instant> = None;
    for coded in inbox {
        is_lost = (is_lost || !coded.is_next) && !coded.is_complete;
        if !is_lost {
            match decoder.picture(&coded.data) {
                Ok(Some(picture)) => {
                    lock(count).see((picture.width, picture.height));
                    source.push_picture(&Frame {
                        width: picture.width,
                        height: picture.height,
                        pixels: Arc::new(picture.pixels),
                    });
                }
                Ok(None) => {}
                Err(_) => is_lost = true,
            }
        }
        if is_lost && asked.is_none_or(|asked| asked.elapsed() > PATIENCE) {
            asked = Some(Instant::now());
            ask();
        }
    }
}
