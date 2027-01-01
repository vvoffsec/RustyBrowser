//! Sound that pages make themselves (Web Audio). Servo works out the samples, in a thread for each
//! `AudioContext`. This gives them to the speakers, decodes files for them, and leads the sound of
//! `<audio>` and `<video>` through them if a page wants that.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
use std::{io, thread};

use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use servo_media::audio::block::{Block, Chunk, FRAMES_PER_BLOCK_USIZE};
use servo_media::audio::decoder::{
    AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
};
use servo_media::audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
use servo_media::audio::sink::{AudioSink, AudioSinkError};
use servo_media::audio::{AudioBackend, AudioStreamReader};
use servo_media::streams::MediaSocket;
use servo_media::streams::registry::MediaStreamId;

use crate::demux::{Event, Step, seconds};
use crate::files;
use crate::live::{Ear, Socket, Track};
use crate::loading::Loading;
use crate::sound::{self, Converter, Samples};
use crate::sounds;
use crate::voice::{self, Voice};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Graph;

impl AudioBackend for Graph {
    type Sink = Output;

    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(FileDecoder)
    }

    fn make_sink() -> Result<Output, AudioSinkError> {
        Ok(Output(RefCell::new(End::Nowhere)))
    }

    /// Reads from one of the wires below, or else from a live track.
    fn make_streamreader(
        id: MediaStreamId,
        rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        let wire = lock(&WIRES).remove(&id).and_then(|wire| wire.upgrade());
        Ok(match wire {
            Some(ends) => Box::new(Wire { id, ends, turn: 0 }),
            None => Box::new(Ear::new(&id, rate)),
        })
    }
}

/// How often samples are worked out.
const STEP: Duration = Duration::from_millis(10);
/// How much waits at the speakers, in milliseconds. It grows when that wasn't enough.
const LEAST_AHEAD: u64 = 40;
const MOST_AHEAD: u64 = 200;
const MORE_AHEAD: u64 = 20;
/// The system takes a lot at once when it opens the speakers.
const FIRST_AHEAD: u64 = 80;

thread_local! {
    /// How long it takes until what this thread works out now is heard.
    static DELAY: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// Where the sound of an `AudioContext`, or of a node that makes a stream, goes.
pub struct Output(RefCell<End>);

enum End {
    Nowhere,
    Speakers(Box<Speaking>),
    Track(Arc<Track>, Converter, u32),
}

impl Output {
    fn with_speakers<T>(&self, action: impl FnOnce(&mut Speaking) -> T) -> Option<T> {
        match &mut *self.0.borrow_mut() {
            End::Speakers(speaking) => Some(action(speaking)),
            _ => None,
        }
    }
}

/// An empty block means silence.
fn samples(chunk: Chunk, rate: u32) -> Samples {
    let block = chunk.blocks.into_iter().next();
    let mut samples = match block.filter(|block| !block.is_empty()) {
        Some(mut block) => Samples {
            channels: block.chan_count().into(),
            values: block.interleave(),
            rate,
        },
        None => Samples {
            channels: 1,
            values: vec![0.; FRAMES_PER_BLOCK_USIZE],
            rate,
        },
    };
    // A page can get such numbers by dividing by zero. The converter would keep them.
    for value in samples.values.iter_mut().filter(|value| !value.is_finite()) {
        *value = 0.;
    }
    samples
}

struct Speaking {
    voice: Box<dyn Voice>,
    converter: Converter,
    rate: u32,
    /// What will be sent with the next step.
    samples: Vec<[f32; 2]>,
    pushed: u64,
    ahead: u64,
    missed: u64,
    /// Whether the speakers should start as soon as enough is there.
    is_starting: bool,
    alarm: Sender<()>,
    is_alarm_set: Arc<AtomicBool>,
}

impl Speaking {
    fn new(rate: f32, wakes: Sender<AudioRenderThreadMsg>) -> io::Result<Self> {
        let (alarm, alarms) = mpsc::channel();
        let is_alarm_set = Arc::new(AtomicBool::new(false));
        let is_set = is_alarm_set.clone();
        thread::Builder::new().spawn(move || {
            // Ends together with the sink.
            while alarms.recv().is_ok() {
                thread::sleep(STEP);
                is_set.store(false, Ordering::Release);
                if wakes.send(AudioRenderThreadMsg::SinkNeedData).is_err() {
                    break;
                }
            }
        })?;
        let voice = voice::open();
        Ok(Self {
            converter: Converter::new(voice.rate()),
            voice,
            rate: rate.round() as u32,
            samples: vec![],
            pushed: 0,
            ahead: LEAST_AHEAD,
            missed: 0,
            is_starting: false,
            alarm,
            is_alarm_set,
        })
    }

    fn has_enough(&mut self) -> bool {
        let missed = self.voice.missed();
        if missed > self.missed {
            self.ahead = (self.ahead + MORE_AHEAD).min(MOST_AHEAD);
        }
        self.missed = missed;
        let all = self.pushed + self.samples.len() as u64;
        let rate = u64::from(self.voice.rate());
        let unheard = all.saturating_sub(self.voice.played());
        DELAY.set(Duration::from_secs_f64(unheard as f64 / rate as f64));
        let ahead = if self.is_starting {
            self.ahead.max(FIRST_AHEAD)
        } else {
            self.ahead
        };
        if all.saturating_sub(self.voice.taken()) < rate * ahead / 1000 {
            return false;
        }
        if !self.samples.is_empty() {
            self.pushed = all;
            self.voice.push(std::mem::take(&mut self.samples));
        }
        if std::mem::take(&mut self.is_starting) {
            self.voice.play(true);
        }
        if !self.is_alarm_set.swap(true, Ordering::AcqRel) {
            let _ = self.alarm.send(());
        }
        true
    }

    fn push(&mut self, chunk: Chunk) {
        let samples = samples(chunk, self.rate);
        self.samples.append(&mut self.converter.convert(&samples));
    }
}

impl AudioSink for Output {
    fn init(&self, rate: f32, wakes: Sender<AudioRenderThreadMsg>) -> Result<(), AudioSinkError> {
        let speaking = Speaking::new(rate, wakes);
        let speaking = speaking.map_err(|error| AudioSinkError::Backend(error.to_string()))?;
        *self.0.borrow_mut() = End::Speakers(Box::new(speaking));
        Ok(())
    }

    fn init_stream(
        &self,
        _: u8,
        rate: f32,
        socket: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        if let Some(Socket(track)) = socket.as_any().downcast_ref() {
            let converter = Converter::new(sounds::RATE);
            let rate = rate.round() as u32;
            *self.0.borrow_mut() = End::Track(track.clone(), converter, rate);
        }
        Ok(())
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        self.with_speakers(|speaking| speaking.is_starting = true);
        Ok(())
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        self.with_speakers(|speaking| {
            speaking.is_starting = false;
            speaking.voice.play(false);
        });
        Ok(())
    }

    fn has_enough_data(&self) -> bool {
        self.with_speakers(Speaking::has_enough).unwrap_or(true)
    }

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        match &mut *self.0.borrow_mut() {
            End::Nowhere => {}
            End::Speakers(speaking) => speaking.push(chunk),
            End::Track(track, converter, rate) => {
                if let Some(source) = track.source() {
                    source.push_sound(&converter.convert(&samples(chunk, *rate)));
                }
            }
        }
        Ok(())
    }

    /// Only the sink of an `OfflineAudioContext`, which is Servo's, comes to an end.
    fn set_eos_callback(&self, _: SinkEosCallback) {}
}

/// The most values that one file can have, which take a gigabyte.
const MOST_VALUES: usize = 1 << 28;

/// For `decodeAudioData`.
struct FileDecoder;

impl AudioDecoder for FileDecoder {
    fn decode(
        &self,
        data: Vec<u8>,
        callbacks: AudioDecoderCallbacks,
        options: Option<AudioDecoderOptions>,
    ) {
        let _turn = Turn::take();
        let rate = options.unwrap_or_default().sample_rate.round() as u32;
        match decode(data, rate) {
            Ok(channels) => {
                callbacks.ready(channels.len() as u32);
                for (index, channel) in channels.into_iter().enumerate() {
                    callbacks.progress(Box::new(channel), 1 << index);
                }
                callbacks.eos();
            }
            Err(_) => callbacks.error(AudioDecoderError::InvalidMediaFormat),
        }
    }
}

/// Games decode all of their sounds at once, and each has a thread. So they take turns.
struct Turn;

static TURNS: Mutex<usize> = Mutex::new(0);
static TURN_ENDED: Condvar = Condvar::new();

impl Turn {
    fn take() -> Self {
        let most = thread::available_parallelism().map_or(1, usize::from);
        let turns = TURN_ENDED.wait_while(lock(&TURNS), |turns| *turns >= most);
        *turns.unwrap_or_else(PoisonError::into_inner) += 1;
        Self
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *lock(&TURNS) -= 1;
        TURN_ENDED.notify_one();
    }
}

/// Decodes the first sound track of a file, into as many channels as it has.
pub fn decode(data: Vec<u8>, rate: u32) -> Step<Vec<Vec<f32>>> {
    use crate::demux::Stop::Broken;

    let mut loading = Loading::new(Box::new(|_| {}));
    loading.push(data);
    loading.end();
    loading.set_can_jump(true);
    let mut demuxer = files::open(&mut loading)?;
    let mut track = None;
    let mut all = Samples::default();
    // How many samples still have to be left out at the start.
    let mut early = None;
    let (mut end, mut late) = (None, 0);
    loop {
        match demuxer.next(&mut loading) {
            Ok(Event::Header(header)) if track.is_none() => {
                track = header
                    .tracks
                    .iter()
                    .filter(|track| !track.codec.is_video())
                    .find_map(|track| Some((track.id, demuxer.sound(track)?)));
                end = header.duration;
                if track.is_none() {
                    return Err(Broken("nothing in this file can be heard"));
                }
            }
            Ok(Event::Packet(packet)) => {
                let Some((id, decoder)) = &mut track else {
                    continue;
                };
                if packet.track != *id {
                    continue;
                }
                let Some(mut decoded) = decoder.decode(&packet.data) else {
                    continue;
                };
                if all.values.is_empty() {
                    (all.channels, all.rate) = (decoded.channels, decoded.rate);
                }
                if (decoded.channels, decoded.rate) != (all.channels, all.rate) {
                    continue;
                }
                let count = |time| (seconds(time) * f64::from(all.rate)).round() as usize;
                let frames = decoded.values.len() / all.channels;
                // Some formats start with samples that only prepare the decoder.
                let is_marked = packet.time < 0;
                let early =
                    early.get_or_insert_with(|| if is_marked { 0 } else { decoder.early() });
                let skipped = if is_marked {
                    count(packet.time.saturating_neg())
                } else {
                    *early
                };
                let skipped = skipped.min(frames);
                *early = early.saturating_sub(skipped);
                // And the last packet can have more than belongs to the sound.
                let left = end
                    .map(|end| end.saturating_sub(packet.time))
                    .filter(|&left| left > 0);
                let length = packet.duration.into_iter().chain(left).min();
                late = length.map_or(0, |length| frames.saturating_sub(count(length)));
                all.values
                    .extend(decoded.values.drain(skipped * all.channels..));
                // At the new rate, there can be many more.
                let share = f64::from(rate) / f64::from(all.rate);
                if all.values.len() as f64 * share.max(1.) > MOST_VALUES as f64 {
                    return Err(Broken("the sound is too long"));
                }
            }
            // What came before a broken part still counts.
            Ok(Event::End) | Err(_) => break,
            Ok(_) => {}
        }
    }
    all.values
        .truncate(all.values.len().saturating_sub(late * all.channels));
    if all.values.is_empty() {
        return Err(Broken("there's no sound in this file"));
    }
    Ok(sound::channels_at(&all, rate))
}

/// Carries the sound of a media element to an `AudioContext`. The player pushes it in on one side,
/// and the thread of the context pulls it out on the other.
///
/// An element has another player for each file, and the threads of the last one can still be at
/// work. So only the newest player can do something.
#[derive(Clone)]
pub struct Wire {
    id: MediaStreamId,
    ends: Arc<Mutex<Ends>>,
    /// Which player this belongs to.
    turn: u64,
}

/// Wires that no context has taken yet.
static WIRES: LazyLock<Mutex<HashMap<MediaStreamId, Weak<Mutex<Ends>>>>> =
    LazyLock::new(Mutex::default);

/// Without a context that pulls, because it's suspended or the wire leads nowhere, the element goes
/// on silently after this time.
const PATIENCE: Duration = Duration::from_millis(200);

struct Ends {
    rate: u32,
    /// Counts the players.
    turn: u64,
    waiting: VecDeque<[f32; 2]>,
    is_playing: bool,
    volume: f32,
    /// The page may play this file, but not know what's in it.
    is_secret: bool,
    pulled: u64,
    /// When the last of them left, and how long it takes until they are heard.
    left: Instant,
    delay: Duration,
    /// When a context last asked for more, or when the wire last went on without one.
    since: Instant,
    is_pulled: bool,
}

impl Wire {
    pub fn new(rate: f32) -> Self {
        let ends = Arc::new(Mutex::new(Ends {
            rate: rate.round() as u32,
            turn: 0,
            waiting: VecDeque::new(),
            is_playing: false,
            volume: 1.,
            is_secret: true,
            pulled: 0,
            left: Instant::now(),
            delay: Duration::ZERO,
            since: Instant::now(),
            is_pulled: false,
        }));
        let id = MediaStreamId::new();
        let mut wires = lock(&WIRES);
        wires.retain(|_, wire| wire.strong_count() > 0);
        wires.insert(id, Arc::downgrade(&ends));
        Self { id, ends, turn: 0 }
    }

    /// The stream that a context can take.
    pub fn id(&self) -> MediaStreamId {
        self.id
    }

    pub fn set_secret(&self, is_secret: bool) {
        let mut ends = lock(&self.ends);
        // What was secret stays that.
        if ends.is_secret && !is_secret {
            ends.start_turn();
        }
        ends.is_secret = is_secret;
    }

    /// The end for a new player. All others are cut off.
    pub fn take_over(&self) -> Self {
        let turn = lock(&self.ends).start_turn();
        Self {
            turn,
            ..self.clone()
        }
    }

    /// Nothing if another player has taken over.
    fn ends(&self) -> Option<MutexGuard<'_, Ends>> {
        Some(lock(&self.ends)).filter(|ends| ends.turn == self.turn)
    }
}

impl MallocSizeOf for Wire {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        lock(&self.ends).waiting.capacity() * size_of::<[f32; 2]>()
    }
}

impl Ends {
    fn start_turn(&mut self) -> u64 {
        self.turn += 1;
        self.waiting.clear();
        self.pulled = 0;
        self.is_playing = false;
        self.turn
    }

    /// Goes on without a context.
    fn update(&mut self) {
        if !self.is_playing || (self.is_pulled && self.since.elapsed() < PATIENCE) {
            return;
        }
        self.is_pulled = false;
        let count = (self.since.elapsed().as_secs_f64() * f64::from(self.rate)) as usize;
        if count > 0 {
            self.drop_first(count);
            self.since = Instant::now();
        }
    }

    fn drop_first(&mut self, count: usize) {
        let count = count.min(self.waiting.len());
        self.waiting.drain(..count);
        self.pulled += count as u64;
    }
}

impl AudioStreamReader for Wire {
    fn pull(&self) -> Block {
        let mut ends = lock(&self.ends);
        if !ends.is_playing {
            return Block::default();
        }
        let volume = if ends.is_secret { 0. } else { ends.volume };
        let mut values = vec![0.; 2 * FRAMES_PER_BLOCK_USIZE];
        let (left, right) = values.split_at_mut(FRAMES_PER_BLOCK_USIZE);
        for ((left, right), sample) in left.iter_mut().zip(right).zip(&ends.waiting) {
            (*left, *right) = (sample[0] * volume, sample[1] * volume);
        }
        (ends.since, ends.is_pulled) = (Instant::now(), true);
        if !ends.waiting.is_empty() {
            (ends.left, ends.delay) = (ends.since, DELAY.get());
            ends.drop_first(FRAMES_PER_BLOCK_USIZE);
        }
        Block::for_vec(values)
    }

    fn start(&self) {}

    fn stop(&self) {}
}

impl Voice for Wire {
    fn rate(&self) -> u32 {
        lock(&self.ends).rate
    }

    fn push(&self, samples: Vec<[f32; 2]>) {
        if let Some(mut ends) = self.ends() {
            ends.waiting.extend(samples);
        }
    }

    fn play(&self, is_playing: bool) {
        if let Some(mut ends) = self.ends()
            && ends.is_playing != is_playing
        {
            ends.update();
            ends.is_playing = is_playing;
            ends.since = Instant::now();
        }
    }

    fn clear(&self) {
        if let Some(mut ends) = self.ends() {
            ends.waiting.clear();
            ends.pulled = 0;
        }
    }

    fn set_volume(&self, volume: f32) {
        if let Some(mut ends) = self.ends() {
            ends.volume = volume;
        }
    }

    fn played(&self) -> u64 {
        let Some(mut ends) = self.ends() else {
            return 0;
        };
        ends.update();
        if !ends.is_pulled {
            return ends.pulled;
        }
        let missing = ends.delay.saturating_sub(ends.left.elapsed()).as_secs_f64();
        ends.pulled
            .saturating_sub((missing * f64::from(ends.rate)) as u64)
    }

    fn taken(&self) -> u64 {
        self.ends().map_or(0, |ends| ends.pulled)
    }

    fn missed(&self) -> u64 {
        0
    }
}
