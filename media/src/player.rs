//! Plays one file, or what a page hands over. Four threads share the state: one reads, one draws the
//! pictures, one makes the sound, and one shows all of that at the right time.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
use std::{mem, thread};

use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use servo_base::generic_channel::GenericCallback;
use servo_media::player::metadata::Metadata;
use servo_media::player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media::player::{PlaybackState, PlayerError, PlayerEvent, SeekLock};
use servo_media::streams::registry::MediaStreamId;
use servo_media::{ClientContextId, MediaInstance, MediaInstanceError};

use crate::buffers::{Buffers, PACKET};
use crate::demux::{Demuxer, Event, Packet, SECOND, Stop, Time, Track, from_seconds, seconds};
use crate::graph::Wire;
use crate::loading::{Loading, Need};
use crate::pictures::{Picture, Show};
use crate::sound::{Converter, Stretcher};
use crate::voice::{self, Route, Voice};
use crate::{files, live, pictures, sound};

/// How much of the file is read ahead.
const AHEAD: Time = 3 * SECOND;
/// More than this isn't read ahead, unless one of the tracks has nothing left.
const MOST_BYTES_AHEAD: usize = 32 << 20;
/// A track that has nothing while the other one goes on for this long, or for this many bytes, is
/// taken as ended until something comes.
const LONG: Time = 10 * SECOND;
const MOST_BYTES: usize = 256 << 20;
const PICTURES_AHEAD: usize = 3;
/// How much sound waits at the speakers, in parts of a second.
const SOUND_AHEAD: u64 = 3;
/// After playing had to stop for more data, this much has to be there to go on.
const AFTER_STALL: Time = SECOND;
const MOST_BROKEN: usize = 30;
/// How often the page hears where it is.
const REPORT: Duration = Duration::from_millis(40);

pub type Renderer = Arc<Mutex<dyn VideoFrameRenderer>>;

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// Waits for the first picture and sound at this place.
    Filling,
    Running,
    /// Waits for more data in the middle.
    Stalled,
    Ended,
}

/// The packets of one track that weren't decoded yet.
#[derive(Default)]
struct Line {
    exists: bool,
    packets: VecDeque<Packet>,
    bytes: usize,
    /// Everything was decoded, up to the end or to where the track has nothing for long.
    is_done: bool,
}

impl Line {
    fn length(&self) -> Time {
        match (self.packets.front(), self.packets.back()) {
            (Some(first), Some(last)) => last.decode_time - first.decode_time,
            _ => 0,
        }
    }

    fn is_over(&self) -> bool {
        self.is_done && self.packets.is_empty()
    }

    fn pop(&mut self) -> Option<Packet> {
        let packet = self.packets.pop_front()?;
        self.bytes -= packet.data.len() + PACKET;
        Some(packet)
    }

    fn clear(&mut self) {
        *self = Self {
            exists: self.exists,
            ..Self::default()
        };
    }
}

struct State {
    is_closed: bool,
    phase: Phase,
    wants_to_play: bool,
    is_suspended: bool,
    speed: f64,
    volume: f64,
    is_muted: bool,
    /// The whole tab is silent.
    is_silenced: bool,

    /// Counts the jumps to other places. What was read or decoded before a jump is dropped.
    jump: u64,
    target: Time,
    /// Where it was before the jump, in case that the jump isn't possible.
    before: Option<Time>,
    /// The page waits to hear that the jump is done.
    reports_jump: bool,

    video: Line,
    sound: Line,
    is_read: bool,
    /// For data from a page, this is only known at its end.
    duration: Option<Time>,
    /// The end of what was read, for files that don't say how long they are.
    end: Time,
    pictures: VecDeque<Picture>,

    /// How many samples went to the speakers since the jump.
    pushed: u64,
    /// Which samples belong to which times: the first sample, its time, and the speed from there.
    marks: VecDeque<(u64, Time, f64)>,

    position: Time,
    updated: Instant,
}

/// How many pictures there were to show, and how many of these weren't because it was too late.
#[derive(Default)]
pub struct Counts {
    pub all: AtomicU32,
    pub dropped: AtomicU32,
}

impl Counts {
    fn leave_out(&self, number: usize) {
        self.all.fetch_add(number as u32, Ordering::Relaxed);
        self.dropped.fetch_add(number as u32, Ordering::Relaxed);
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    voice: Route,
    loading: Loading,
    /// Read instead of a file.
    buffers: Option<Buffers>,
    events: GenericCallback<PlayerEvent>,
    renderer: Option<Renderer>,
    counts: Arc<Counts>,
}

impl State {
    fn is_running(&self) -> bool {
        self.phase == Phase::Running && self.wants_to_play && !self.is_suspended
    }

    fn sound_is_over(&self, voice: &dyn Voice) -> bool {
        !self.sound.exists || (self.sound.is_over() && voice.played() >= self.pushed)
    }

    /// The time that should be seen and heard now.
    fn now(&mut self, voice: &dyn Voice) -> Time {
        let instant = Instant::now();
        let passed = instant.duration_since(mem::replace(&mut self.updated, instant));
        if !self.is_running() {
            return self.position;
        }
        let now = if self.sound_is_over(voice) {
            self.position + (passed.as_nanos() as f64 * self.speed) as Time
        } else {
            let played = voice.played();
            while self
                .marks
                .get(1)
                .is_some_and(|&(first, ..)| first <= played)
            {
                self.marks.pop_front();
            }
            self.marks
                .front()
                .map_or(self.position, |&(first, time, speed)| {
                    let samples = played.saturating_sub(first) as f64;
                    time + (samples / f64::from(voice.rate()) * speed * SECOND as f64) as Time
                })
        };
        // A slow computer only looks here after the end, and the last sound can have silence behind it.
        let now = if self.is_read { now.min(self.end) } else { now };
        // The speakers only say from time to time how far they are.
        self.position = self.position.max(now);
        self.position
    }

    fn lines(&self) -> impl Iterator<Item = &Line> {
        [&self.video, &self.sound]
            .into_iter()
            .filter(|line| line.exists)
    }

    /// The reader can wait.
    fn has_enough(&self) -> bool {
        let bytes: usize = self.lines().map(|line| line.bytes).sum();
        let is_filled = |line: &Line| line.is_over() || !line.packets.is_empty();
        self.is_read
            || self
                .lines()
                .all(|line| line.is_over() || line.length() >= AHEAD)
            || (bytes >= MOST_BYTES_AHEAD && self.lines().all(is_filled))
            || bytes >= MOST_BYTES
    }

    /// Nothing more comes for a track that has no packets left, or not for long.
    fn has_ended(&self) -> bool {
        self.is_read
            || self
                .lines()
                .any(|line| line.length() >= LONG || line.bytes >= MOST_BYTES)
    }

    fn is_filled(&self, voice: &dyn Voice, is_from_page: bool) -> bool {
        let has_picture = !self.video.exists || self.video.is_over() || !self.pictures.is_empty();
        let has_sound = !self.sound.exists
            || self.sound.is_over()
            || self.pushed.saturating_sub(voice.played())
                >= u64::from(voice.rate()) / SOUND_AHEAD / 2;
        // A page adds seconds at a time.
        has_picture
            && has_sound
            && (self.phase == Phase::Filling
                || is_from_page
                || self.has_enough()
                || self
                    .lines()
                    .all(|line| line.is_over() || line.length() >= AFTER_STALL))
    }

    /// Playing can't go on, because the file isn't loaded fast enough.
    fn is_starved(&self, voice: &dyn Voice) -> bool {
        if self.is_read {
            return false;
        }
        let is_empty = |line: &Line| line.exists && line.packets.is_empty() && !line.is_done;
        let lacks_pictures = is_empty(&self.video) && self.pictures.is_empty();
        let lacks_sound =
            is_empty(&self.sound) && voice.played() + u64::from(voice.rate()) / 50 >= self.pushed;
        lacks_pictures || lacks_sound
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_for<'a>(&self, state: MutexGuard<'a, State>, time: Duration) -> MutexGuard<'a, State> {
        self.changed
            .wait_timeout(state, time)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    fn send(&self, event: PlayerEvent) {
        let _ = self.events.send(event);
    }

    /// Changes something, and lets the threads and the speakers know.
    fn change(&self, action: impl FnOnce(&mut State)) {
        let mut state = self.state();
        if state.is_closed {
            return;
        }
        state.now(&self.voice);
        action(&mut state);
        self.voice.play(state.is_running());
        let is_silent = state.is_muted || state.is_silenced;
        self.voice
            .set_volume(if is_silent { 0. } else { state.volume as f32 });
        drop(state);
        self.changed.notify_all();
    }

    fn jump(&self, target: Time) {
        self.go_to(|state| {
            state.reports_jump = true;
            match state.phase {
                Phase::Filling => {}
                Phase::Ended => state.before = None,
                _ => state.before = Some(state.position),
            }
            target
        });
    }

    fn go_to(&self, choose: impl FnOnce(&mut State) -> Time) {
        self.change(|state| {
            let target = choose(state);
            if let Some(buffers) = &self.buffers {
                state.duration = buffers.end();
            }
            // The last picture ends a bit before the end.
            let last = state
                .duration
                .map_or(target, |duration| duration - SECOND / 20);
            state.jump += 1;
            state.target = target.min(last).max(0);
            state.position = state.target;
            state.phase = Phase::Filling;
            state.is_read = false;
            state.video.clear();
            state.sound.clear();
            state.pictures.clear();
            state.pushed = 0;
            state.marks.clear();
            self.voice.clear();
        });
        self.loading.interrupt();
        if let Some(buffers) = &self.buffers {
            buffers.interrupt();
        }
    }

    fn read(self: &Arc<Self>) {
        if let Err(message) = self.read_all() {
            self.send(PlayerEvent::Error(message.into()));
        }
    }

    fn read_all(self: &Arc<Self>) -> Result<(), &'static str> {
        let mut loading = self.loading.clone();
        let mut demuxer = self
            .buffers
            .clone()
            .map(|buffers| Box::new(buffers) as Box<dyn Demuxer>);
        let mut ids = None;
        let mut done_jump = 0;
        loop {
            loading.go_on();
            if let Some(buffers) = &self.buffers {
                buffers.go_on();
            }
            let mut state = self.state();
            if state.is_closed {
                return Ok(());
            }
            let (jump, target) = (state.jump, state.target);
            let mut step = Ok(Event::Nothing);
            if let Some(demuxer) = &mut demuxer {
                if ids.is_some() && jump != done_jump {
                    drop(state);
                    step = demuxer.seek(target, &mut loading).map(|()| Event::Nothing);
                    if step.is_ok() {
                        done_jump = jump;
                    }
                } else if ids.is_some()
                    && state.has_enough()
                    // The page can still add something after the end.
                    && !(state.is_read && self.buffers.is_some())
                {
                    drop(self.wait(state));
                    continue;
                } else {
                    drop(state);
                    step = demuxer.next(&mut loading);
                }
            } else {
                drop(state);
                match files::open(&mut loading) {
                    Ok(opened) => demuxer = Some(opened),
                    Err(stop) => step = Err(stop),
                }
            }
            match step {
                Ok(Event::Header(_)) if ids.is_some() => {}
                Ok(Event::Header(header)) => {
                    let Some(demuxer) = &demuxer else { continue };
                    ids = Some(self.start(&header, &**demuxer)?);
                }
                Ok(Event::Packet(packet)) => {
                    let Some((video, sound)) = ids else { continue };
                    state = self.state();
                    if state.jump != jump {
                        continue;
                    }
                    let end = packet.time + packet.duration.unwrap_or(0);
                    state.end = state.end.max(end);
                    let line = if Some(packet.track) == video {
                        &mut state.video
                    } else if Some(packet.track) == sound {
                        &mut state.sound
                    } else {
                        continue;
                    };
                    line.bytes += packet.data.len() + PACKET;
                    line.packets.push_back(packet);
                    drop(state);
                    self.changed.notify_all();
                }
                Ok(Event::Gone(id)) => {
                    let Some((video, sound)) = ids else { continue };
                    self.change(|state| {
                        if Some(id) == video {
                            state.video = Line::default();
                        } else if Some(id) == sound {
                            state.sound = Line::default();
                        }
                    });
                }
                Ok(Event::More) => self.change(|state| {
                    state.duration = None;
                    state.is_read = false;
                    state.video.is_done = false;
                    state.sound.is_done = false;
                    if state.phase == Phase::Ended {
                        state.phase = Phase::Stalled;
                    }
                }),
                Ok(Event::Nothing | Event::Unknown | Event::Segment) | Err(Stop::Interrupted) => {}
                Err(Stop::Broken(message)) if ids.is_none() => return Err(message),
                Err(Stop::TooShort | Stop::NeedMore) | Ok(Event::End) if ids.is_none() => {
                    return Err("the file ends too early");
                }
                Err(Stop::LetGo) => {
                    let mut state = self.state();
                    if state.jump != jump {
                        continue;
                    }
                    let before = state
                        .before
                        .take()
                        .ok_or("this part can't be loaded again")?;
                    drop(state);
                    self.go_to(|state| {
                        if state.jump == jump {
                            before
                        } else {
                            state.target
                        }
                    });
                }
                // What came before a broken part still gets played.
                Ok(Event::End) | Err(_) => {
                    done_jump = jump;
                    let mut state = self.state();
                    if state.jump == jump {
                        state.is_read = true;
                        if let Some(buffers) = &self.buffers {
                            state.duration = buffers.end();
                        }
                    }
                    drop(state);
                    self.changed.notify_all();
                }
            }
        }
    }

    /// Chooses the tracks, and starts to play them.
    fn start(
        self: &Arc<Self>,
        header: &crate::demux::Header,
        demuxer: &dyn Demuxer,
    ) -> Result<(Option<u32>, Option<u32>), &'static str> {
        const NO_THREAD: &str = "there can't be more threads";
        let video = header
            .tracks
            .iter()
            .filter(|_| self.renderer.is_some())
            .find_map(|track| Some((track, pictures::decoder(track)?)));
        let sound = header
            .tracks
            .iter()
            .filter(|track| !track.codec.is_video())
            .find_map(|track| Some((track, demuxer.sound(track)?)));
        if video.is_none() && sound.is_none() {
            return Err("nothing in this file can be played");
        }
        let mut state = self.state();
        state.duration = header.duration;
        state.video.exists = video.is_some();
        state.sound.exists = sound.is_some();
        drop(state);
        let name = |is_there: bool, name: &str| is_there.then(|| name.to_owned());
        self.send(PlayerEvent::MetadataUpdated(Metadata {
            duration: header
                .duration
                .map(|time| Duration::from_nanos(time.unsigned_abs())),
            width: video.as_ref().map_or(0, |(track, _)| track.width),
            height: video.as_ref().map_or(0, |(track, _)| track.height),
            format: String::new(),
            is_seekable: true,
            video_tracks: name(video.is_some(), "video").into_iter().collect(),
            audio_tracks: name(sound.is_some(), "sound").into_iter().collect(),
            is_live: false,
            title: None,
        }));
        let ids = (
            video.as_ref().map(|(track, _)| track.id),
            sound.as_ref().map(|(track, _)| track.id),
        );
        if let Some((track, decoder)) = video {
            let (shared, track) = (self.clone(), track.clone());
            spawn(move || shared.draw(decoder, track)).ok_or(NO_THREAD)?;
        }
        if let Some((track, decoder)) = sound {
            let (shared, track) = (self.clone(), track.clone());
            spawn(move || shared.make_sound(decoder, track)).ok_or(NO_THREAD)?;
        }
        let shared = self.clone();
        spawn(move || shared.show()).ok_or(NO_THREAD)?;
        Ok(ids)
    }

    fn draw(&self, mut decoder: Box<dyn pictures::Decoder>, mut track: Track) {
        let mut jump = 0;
        let mut drawing = Drawing {
            shared: self,
            jump,
            target: 0,
            gap: 0,
            last: None,
        };
        let (mut broken, mut has_worked) = (0, false);
        loop {
            let mut state = self.state();
            if state.is_closed {
                return;
            }
            if state.jump != jump {
                jump = state.jump;
                drawing = Drawing {
                    shared: self,
                    jump,
                    target: state.target,
                    gap: 0,
                    last: None,
                };
                drop(state);
                decoder.reset();
                continue;
            }
            if state.pictures.len() >= PICTURES_AHEAD || state.video.is_over() {
                drop(self.wait(state));
                continue;
            }
            // If this computer is too slow, go on at the next picture that needs none before it.
            let now = state.now(&self.voice);
            if state
                .video
                .packets
                .front()
                .is_some_and(|packet| packet.time < now - SECOND / 2)
                && state.phase == Phase::Running
                && let Some(key) = state
                    .video
                    .packets
                    .iter()
                    .rposition(|packet| packet.is_key && packet.time <= now)
            {
                (0..key).for_each(|_| drop(state.video.pop()));
                self.counts.leave_out(key);
                if key > 0 {
                    // Otherwise it would miss the pictures that were left out.
                    decoder.reset();
                }
            }
            if let Some(packet) = state.video.pop() {
                state.video.is_done = false;
                drop(state);
                self.changed.notify_all();
                if let Some(new) = packet.setup.as_deref()
                    && *new != track
                {
                    decoder.finish(&mut drawing);
                    let Some(new_decoder) = pictures::decoder(new) else {
                        return self.send(PlayerEvent::Error("the video can't be decoded".into()));
                    };
                    decoder = new_decoder;
                    track = new.clone();
                }
                let result = decoder.decode(&packet, &mut drawing);
                has_worked |= drawing.last.is_some();
                if result.is_ok() {
                    broken = 0;
                } else if decoder.is_gone() {
                    return self.send(PlayerEvent::Error("the video can't be decoded".into()));
                } else {
                    broken += 1;
                    if broken == MOST_BROKEN && !has_worked {
                        self.send(PlayerEvent::Error("the video can't be decoded".into()));
                    }
                }
            } else if state.has_ended() {
                drop(state);
                decoder.finish(&mut drawing);
                let mut state = self.state();
                if state.jump == jump {
                    state.video.is_done = true;
                }
                drop(state);
                self.changed.notify_all();
            } else {
                drop(self.wait(state));
            }
        }
    }

    fn make_sound(&self, mut decoder: sound::Decoder, mut track: Track) {
        let mut rate = self.voice.rate();
        let mut converter = Converter::new(rate);
        let mut stretcher = Stretcher::new(rate);
        let mut jump = 0;
        let mut speed = 1.;
        // The time after the last sample.
        let mut end = 0;
        loop {
            let mut state = self.state();
            if state.is_closed {
                return;
            }
            if state.jump != jump {
                (jump, end) = (state.jump, state.target);
                decoder.reset();
                // The sound may go somewhere else from here on.
                rate = self.voice.rate();
                converter = Converter::new(rate);
                stretcher = Stretcher::new(rate);
            }
            let samples = |time: Time| (seconds(time) * f64::from(rate)) as usize;
            let waiting = state.pushed.saturating_sub(self.voice.played());
            if waiting >= u64::from(rate) / SOUND_AHEAD {
                drop(self.wait_for(state, Duration::from_millis(50)));
                continue;
            }
            let Some(next) = state.sound.packets.front().map(|packet| packet.time) else {
                if state.has_ended() && !state.sound.is_done {
                    state.sound.is_done = true;
                    drop(state);
                    self.changed.notify_all();
                } else {
                    drop(self.wait(state));
                }
                continue;
            };
            if state.sound.is_done && waiting == 0 {
                // The pictures went on without it.
                end = end.max(state.now(&self.voice));
            }
            let mut gap = next - end;
            if gap > LONG && state.pushed == 0 && state.target == 0 {
                // Maybe this is a stream that doesn't start at zero.
                let first = state.pictures.front().map(|picture| picture.time);
                if first.is_none() && state.video.exists && !state.video.is_over() {
                    drop(self.wait(state));
                    continue;
                }
                if first.is_none_or(|first| first > next - LONG) {
                    (end, gap) = (next, 0);
                }
            }
            let new_speed = state.speed;
            // When it's slow, it takes longer.
            let part = (SECOND as f64 * new_speed.min(1.)) as Time;
            let start = end;
            let mut decoded;
            if gap > part {
                // A long gap is filled bit by bit.
                drop(state);
                decoded = vec![[0.; 2]; samples(part)];
                end += part;
            } else {
                let Some(packet) = state.sound.pop() else {
                    continue;
                };
                drop(state);
                self.changed.notify_all();
                if let Some(new) = packet.setup.as_deref()
                    && *new != track
                {
                    let Some(new_decoder) = sound::Decoder::new(new) else {
                        return self.send(PlayerEvent::Error("the sound can't be decoded".into()));
                    };
                    decoder = new_decoder;
                    track = new.clone();
                }
                let Some(sound) = decoder.decode(&packet.data) else {
                    if decoder.is_gone() {
                        return self.send(PlayerEvent::Error("the sound can't be decoded".into()));
                    }
                    continue;
                };
                decoded = converter.convert(&sound);
                let length = (decoded.len() as f64 / f64::from(rate) * SECOND as f64) as Time;
                // Keeps the sound with the pictures, but small differences are only rounding.
                if gap > SECOND / 20 {
                    decoded.splice(..0, vec![[0.; 2]; samples(gap)]);
                } else if gap < -SECOND / 20 || (gap < 0 && end == 0) {
                    decoded.drain(..samples(-gap).min(decoded.len()));
                }
                end = if gap.abs() > SECOND / 20 {
                    (packet.time + length).max(end)
                } else {
                    end + length
                };
            }
            if decoded.is_empty() {
                continue;
            }
            if new_speed != 1. {
                decoded = stretcher.stretch(&decoded, new_speed);
            } else if speed != 1. {
                stretcher.reset();
            }
            speed = new_speed;
            // The speakers don't take more than two seconds, and slow sound can be longer.
            for (index, part) in decoded.chunks(rate as usize).enumerate() {
                let mut state = self.state();
                let is_there = |state: &State| state.jump == jump && !state.is_closed;
                while is_there(&state)
                    && state.pushed.saturating_sub(self.voice.played())
                        >= u64::from(rate) / SOUND_AHEAD
                {
                    state = self.wait_for(state, Duration::from_millis(50));
                }
                if !is_there(&state) {
                    break;
                }
                let mark = (state.pushed, start, speed);
                if index == 0
                    && state.marks.back().is_none_or(|&(first, time, old_speed)| {
                        let passed = (mark.0 - first) as f64 / f64::from(rate) * old_speed;
                        let time = time + from_seconds(passed);
                        speed != old_speed || (time - start).abs() > SECOND / 50
                    })
                {
                    state.marks.push_back(mark);
                }
                state.pushed += part.len() as u64;
                state.sound.is_done = false;
                self.voice.push(part.to_vec());
                drop(state);
                self.changed.notify_all();
            }
        }
    }

    /// Shows the pictures when it's their time, and says what happens.
    fn show(&self) {
        let mut is_new = true;
        let mut reported = None;
        loop {
            let mut state = self.state();
            if state.is_closed {
                return;
            }
            let mut events = vec![];
            let mut picture = None;
            if matches!(state.phase, Phase::Filling | Phase::Stalled) {
                if !state.is_filled(&self.voice, self.buffers.is_some()) {
                    drop(self.wait(state));
                    continue;
                }
                if state.phase == Phase::Filling {
                    state.before = None;
                    picture = state.pictures.pop_front();
                    if mem::take(&mut state.reports_jump) {
                        events.push(PlayerEvent::SeekDone(seconds(state.position)));
                    }
                }
                state.updated = Instant::now();
                let was_stalled = mem::replace(&mut state.phase, Phase::Running) == Phase::Stalled;
                self.voice.play(state.is_running());
                if mem::take(&mut is_new) || was_stalled {
                    events.push(PlayerEvent::StateChanged(if state.wants_to_play {
                        PlaybackState::Playing
                    } else {
                        PlaybackState::Paused
                    }));
                }
            }
            let now = state.now(&self.voice);
            while state
                .pictures
                .front()
                .is_some_and(|picture| picture.time <= now)
            {
                if mem::replace(&mut picture, state.pictures.pop_front()).is_some() {
                    self.counts.leave_out(1);
                }
            }
            let is_running = state.is_running();
            if is_running {
                if reported.is_none_or(|(_, last): (u64, Instant)| last.elapsed() >= REPORT) {
                    reported = Some((state.jump, Instant::now()));
                    events.push(PlayerEvent::PositionChanged(seconds(now)));
                }
                let is_over = (!state.video.exists
                    || (state.video.is_over() && state.pictures.is_empty()))
                    && state.sound_is_over(&self.voice);
                // The last picture stays until the end too.
                let end = state.duration.unwrap_or(state.end).min(state.end.max(now));
                if state.is_read && is_over && now >= end {
                    state.phase = Phase::Ended;
                    self.voice.play(false);
                    let end = state.duration.filter(|duration| duration - now < SECOND);
                    state.position = end.unwrap_or(now);
                    // A page decides itself how long this is.
                    if self.buffers.is_none() && (end != state.duration || end.is_none()) {
                        state.duration = Some(state.position);
                        let duration = Duration::from_nanos(state.position.unsigned_abs());
                        events.push(PlayerEvent::DurationChanged(Some(duration)));
                    }
                    events.push(PlayerEvent::PositionChanged(seconds(state.position)));
                    events.push(PlayerEvent::EndOfStream);
                } else if state.is_starved(&self.voice) {
                    state.phase = Phase::Stalled;
                    self.voice.play(false);
                    events.push(PlayerEvent::StateChanged(PlaybackState::Buffering));
                }
            }
            if events.is_empty() && picture.is_none() {
                if is_running {
                    let next = state.pictures.front().map(|picture| picture.time - now);
                    let next = next.map_or(REPORT, |time| {
                        Duration::from_nanos((time.max(0) as f64 / state.speed) as u64)
                    });
                    let pause = next.clamp(Duration::from_millis(1), REPORT);
                    drop(self.wait_for(state, pause));
                } else {
                    drop(self.wait(state));
                }
                continue;
            }
            drop(state);
            self.changed.notify_all();
            if let Some(picture) = picture {
                self.render(picture);
            }
            events.into_iter().for_each(|event| self.send(event));
        }
    }

    fn render(&self, picture: Picture) {
        let frame = video_frame(picture.width, picture.height, Arc::new(picture.pixels));
        if let Some(renderer) = &self.renderer
            && let Some(frame) = frame
        {
            let mut renderer = renderer.lock().unwrap_or_else(PoisonError::into_inner);
            // The next player has the same renderer. The page looks at that only after it has closed
            // this one, so with the lock, nothing can come too late.
            if self.state().is_closed {
                return;
            }
            self.counts.all.fetch_add(1, Ordering::Relaxed);
            renderer.render(frame);
            drop(renderer);
            self.send(PlayerEvent::VideoFrameUpdated);
        }
    }
}

/// `None` if there are too many threads already.
fn spawn(action: impl FnOnce() + Send + 'static) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new().spawn(action).ok()
}

pub(crate) fn video_frame(width: u32, height: u32, pixels: Arc<Vec<u8>>) -> Option<VideoFrame> {
    VideoFrame::new(width as i32, height as i32, Arc::new(Pixels(pixels)))
}

struct Pixels(Arc<Vec<u8>>);

impl Buffer for Pixels {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.0.clone()))
    }
}

impl MallocSizeOf for Pixels {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        self.0.capacity()
    }
}

/// Takes the pictures from the decoder.
struct Drawing<'a> {
    shared: &'a Shared,
    jump: u64,
    target: Time,
    /// How long the last picture was.
    gap: Time,
    last: Option<Time>,
}

impl Show for Drawing<'_> {
    fn wants(&mut self, time: Time) -> bool {
        if let Some(last) = self.last {
            // A page can replace what was read, and then decoding starts somewhat earlier.
            if time <= last {
                return false;
            }
            self.gap = (time - last).min(SECOND);
        }
        self.last = Some(time);
        let mut state = self.shared.state();
        let end = time + self.gap;
        // Late pictures are only shown so that something moves.
        let is_late = state.phase == Phase::Running && {
            let now = state.now(&self.shared.voice);
            end < now && !state.pictures.is_empty()
        };
        if is_late {
            self.shared.counts.leave_out(1);
        }
        state.jump == self.jump && (end > self.target || time >= self.target) && !is_late
    }

    fn show(&mut self, picture: Picture) {
        let mut state = self.shared.state();
        if state.jump == self.jump {
            state.pictures.push_back(picture);
        }
        drop(state);
        self.shared.changed.notify_all();
    }
}

pub struct Player(Arc<Shared>);

type Players = Vec<(ClientContextId, Weak<Shared>)>;

/// All players of this process, and the pages that they belong to.
fn players() -> MutexGuard<'static, Players> {
    static PLAYERS: Mutex<Players> = Mutex::new(vec![]);
    PLAYERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stops the players of a page that isn't shown any more, or lets them go on.
pub fn suspend_all(page: ClientContextId, is_suspended: bool) {
    let players = players().clone();
    for player in players.iter().filter(|(owner, _)| *owner == page) {
        if let Some(player) = player.1.upgrade() {
            player.change(|state| state.is_suspended = is_suspended);
        }
    }
    live::suspend_all(page, is_suspended);
}

/// Leads the sound of a player somewhere else from now on. The number is its `get_id`.
pub fn connect(id: usize, wire: Wire) {
    let players = players().clone();
    let player = players.iter().filter_map(|(_, player)| player.upgrade());
    if let Some(player) = player
        .into_iter()
        .find(|player| Arc::as_ptr(player).addr() == id)
    {
        // What waits at the speakers has to be made again, for the other end.
        player.go_to(|state| {
            player.voice.change(Box::new(wire.take_over()));
            state.position
        });
    } else {
        live::connect(id, &wire);
    }
}

impl Player {
    /// Plays a file, or what a page hands over. The sound goes to the speakers if there's no wire.
    pub fn new(
        page: ClientContextId,
        events: GenericCallback<PlayerEvent>,
        renderer: Option<Renderer>,
        buffers: Option<Buffers>,
        wire: Option<Wire>,
    ) -> Self {
        let needs = events.clone();
        let loading = Loading::new(Box::new(move |need| {
            let _ = needs.send(match need {
                Need::Pause => PlayerEvent::EnoughData,
                Need::Data => PlayerEvent::NeedData,
                Need::From(position, lock_channel) => {
                    PlayerEvent::SeekData(position, SeekLock { lock_channel })
                }
            });
        }));
        let state = State {
            is_closed: false,
            phase: Phase::Filling,
            wants_to_play: false,
            is_suspended: false,
            speed: 1.,
            volume: 1.,
            is_muted: false,
            is_silenced: false,
            jump: 0,
            target: 0,
            before: None,
            reports_jump: false,
            video: Line::default(),
            sound: Line::default(),
            is_read: false,
            duration: None,
            end: 0,
            pictures: VecDeque::new(),
            pushed: 0,
            marks: VecDeque::new(),
            position: 0,
            updated: Instant::now(),
        };
        // The last player of an element may still be at work.
        let wire = wire.map(|wire| wire.take_over());
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            changed: Condvar::new(),
            voice: Route::new(wire.map_or_else(voice::open, |wire| Box::new(wire))),
            loading,
            buffers,
            events,
            renderer,
            counts: Arc::default(),
        });
        // The page's code only hands over data after this.
        shared.send(PlayerEvent::NeedData);
        let reader = shared.clone();
        if spawn(move || reader.read()).is_none() {
            shared.send(PlayerEvent::Error("there can't be more threads".into()));
        }
        let mut players = players();
        players.retain(|(_, player)| player.strong_count() > 0);
        players.push((page, Arc::downgrade(&shared)));
        Self(shared)
    }

    pub fn counts(&self) -> Arc<Counts> {
        self.0.counts.clone()
    }

    fn set_playing(&self, is_playing: bool) {
        let mut is_new = false;
        self.0.change(|state| {
            is_new = state.wants_to_play != is_playing;
            state.wants_to_play = is_playing;
        });
        // The others are reported when they are over.
        if is_new && !matches!(self.0.state().phase, Phase::Filling | Phase::Stalled) {
            self.0.send(PlayerEvent::StateChanged(if is_playing {
                PlaybackState::Playing
            } else {
                PlaybackState::Paused
            }));
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.0.change(|state| {
            state.is_closed = true;
            state.wants_to_play = false;
            self.0.voice.clear();
        });
        self.0.loading.close();
        if let Some(buffers) = &self.0.buffers {
            buffers.close();
        }
    }
}

impl MallocSizeOf for Player {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        let state = self.0.state();
        let packets: usize = state.lines().map(|line| line.bytes).sum();
        let pictures: usize = state
            .pictures
            .iter()
            .map(|picture| picture.pixels.len())
            .sum();
        let buffers = self.0.buffers.as_ref().map_or(0, Buffers::kept);
        packets + pictures + self.0.loading.kept() + buffers
    }
}

impl MediaInstance for Player {
    fn get_id(&self) -> usize {
        Arc::as_ptr(&self.0).addr()
    }

    fn mute(&self, is_silenced: bool) -> Result<(), MediaInstanceError> {
        self.0.change(|state| state.is_silenced = is_silenced);
        Ok(())
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.0.change(|state| state.is_suspended = true);
        Ok(())
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        self.0.change(|state| state.is_suspended = false);
        Ok(())
    }
}

impl servo_media::player::Player for Player {
    fn play(&self) -> Result<(), PlayerError> {
        self.set_playing(true);
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        self.set_playing(false);
        Ok(())
    }

    fn paused(&self) -> bool {
        !self.0.state().wants_to_play
    }

    fn can_resume(&self) -> bool {
        !self.0.state().is_closed
    }

    fn stop(&self) -> Result<(), PlayerError> {
        self.pause()
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        self.0.jump(from_seconds(time));
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        if let Some(buffers) = &self.0.buffers {
            return buffers.seekable();
        }
        let duration = self.0.state().duration.map(seconds);
        duration.map(|duration| 0. ..duration).into_iter().collect()
    }

    fn set_mute(&self, is_muted: bool) -> Result<(), PlayerError> {
        self.0.change(|state| state.is_muted = is_muted);
        Ok(())
    }

    fn muted(&self) -> bool {
        self.0.state().is_muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        self.0.change(|state| state.volume = volume.clamp(0., 1.));
        Ok(())
    }

    fn volume(&self) -> f64 {
        self.0.state().volume
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        self.0.loading.set_size(size);
        Ok(())
    }

    fn set_seekable(&self, can_jump: bool) -> Result<(), PlayerError> {
        self.0.loading.set_can_jump(can_jump);
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, speed: f64) -> Result<(), PlayerError> {
        // Like other browsers. Playing backwards isn't supported.
        self.0
            .change(|state| state.speed = speed.clamp(1. / 16., 16.));
        Ok(())
    }

    fn playback_rate(&self) -> f64 {
        self.0.state().speed
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        // Otherwise the page's code stops the request.
        if self.0.loading.push(data) {
            Ok(())
        } else {
            Err(PlayerError::EnoughData)
        }
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        self.0.loading.end();
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        if let Some(buffers) = &self.0.buffers {
            return buffers.buffered();
        }
        let Some(duration) = self.0.state().duration.map(seconds) else {
            return vec![];
        };
        let parts = self.0.loading.loaded();
        parts
            .into_iter()
            .map(|(start, end)| start * duration..end * duration)
            .collect()
    }

    fn set_stream(&self, _: &MediaStreamId, _: bool) -> Result<(), PlayerError> {
        Err(PlayerError::SetStreamFailed)
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    fn set_audio_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_video_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
}
