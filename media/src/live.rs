//! Sound and pictures that are only there now, such as those of a microphone. A source gives them to
//! the tracks that a page has made from it, and each track to what the page has connected with it.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use servo_base::generic_channel::GenericCallback;
use servo_media::MediaInstance;
use servo_media::audio::AudioStreamReader;
use servo_media::audio::block::{Block, FRAMES_PER_BLOCK_USIZE};
use servo_media::player::metadata::Metadata;
use servo_media::player::{PlaybackState, PlayerError, PlayerEvent};
use servo_media::streams::registry::MediaStreamId;
use servo_media::streams::{MediaSocket, MediaStreamType};
use servo_media::{ClientContextId, MediaInstanceError};

use crate::graph::Wire;
use crate::player::{Counts, Renderer, video_frame};
use crate::sound::{Converter, Samples};
use crate::sounds::RATE;
use crate::voice::{self, Route, Voice};

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One picture, with the bytes in the order blue, green, red and alpha.
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Vec<u8>>,
}

/// What a track leads to.
pub trait Listener: Send + Sync {
    /// Left and right, `RATE` times per second.
    fn hear(&self, _: &[[f32; 2]]) {}
    fn see(&self, _: &Frame) {}
    /// Nothing more comes.
    fn end(&self) {}
}

type OnEnd = Box<dyn FnOnce() + Send>;

pub struct Source {
    kind: MediaStreamType,
    tracks: Mutex<Vec<Weak<Track>>>,
    /// None once it has ended.
    on_end: Mutex<Option<Vec<OnEnd>>>,
    /// Of the last picture.
    size: Mutex<Option<(u32, u32)>>,
}

impl Source {
    pub fn new(kind: MediaStreamType) -> Arc<Self> {
        Arc::new(Self {
            kind,
            tracks: Mutex::default(),
            on_end: Mutex::new(Some(vec![])),
            size: Mutex::default(),
        })
    }

    pub fn kind(&self) -> MediaStreamType {
        self.kind
    }

    /// Without those that were stopped, because nothing may come from them any more.
    fn tracks(&self) -> Vec<Arc<Track>> {
        let all: Vec<_> = {
            let mut tracks = lock(&self.tracks);
            tracks.retain(|track| track.strong_count() > 0);
            tracks.iter().filter_map(Weak::upgrade).collect()
        };
        all.into_iter().filter(|it| !it.has_stopped()).collect()
    }

    pub fn push_sound(&self, sound: &[[f32; 2]]) {
        for track in self.tracks() {
            if track.is_enabled() {
                track.for_listeners(|listener| listener.hear(sound));
            } else {
                let silence = vec![[0.; 2]; sound.len()];
                track.for_listeners(|listener| listener.hear(&silence));
            }
        }
    }

    pub fn push_picture(&self, picture: &Frame) {
        *lock(&self.size) = Some((picture.width, picture.height));
        for track in self.tracks() {
            if track.is_enabled() {
                track.for_listeners(|listener| listener.see(picture));
            } else {
                // One that is turned off is black.
                let pixels = picture.pixels.as_chunks().0.iter();
                let black = pixels.flat_map(|[_, _, _, alpha]| [0, 0, 0, *alpha]);
                let black = Frame {
                    pixels: Arc::new(black.collect()),
                    ..*picture
                };
                track.for_listeners(|listener| listener.see(&black));
            }
        }
    }

    /// Runs this once the source ends by itself. Not if the page has stopped all of its tracks.
    pub fn on_end(&self, action: impl FnOnce() + Send + 'static) {
        match &mut *lock(&self.on_end) {
            Some(actions) => actions.push(Box::new(action)),
            None => action(),
        }
    }

    pub fn has_ended(&self) -> bool {
        lock(&self.on_end).is_none()
    }

    pub fn end(&self) {
        let actions = lock(&self.on_end).take();
        for track in self.tracks() {
            track.stop();
        }
        for action in actions.into_iter().flatten() {
            action();
        }
    }
}

/// Belongs to one `MediaStreamTrack` of the page.
pub struct Track {
    id: MediaStreamId,
    kind: MediaStreamType,
    /// None once it was stopped.
    source: Mutex<Option<Arc<Source>>>,
    is_enabled: AtomicBool,
    listeners: Mutex<Vec<Weak<dyn Listener>>>,
}

/// So that they can be found by their numbers, which is all that Servo passes on.
static TRACKS: LazyLock<Mutex<HashMap<MediaStreamId, Weak<Track>>>> = LazyLock::new(Mutex::default);

impl Track {
    pub fn new(source: &Arc<Source>) -> Arc<Self> {
        // So that the source can't end before it knows this track.
        let on_end = lock(&source.on_end);
        let has_ended = on_end.is_none();
        let track = Arc::new(Self {
            id: MediaStreamId::new(),
            kind: source.kind,
            source: Mutex::new((!has_ended).then(|| source.clone())),
            is_enabled: AtomicBool::new(true),
            listeners: Mutex::default(),
        });
        lock(&source.tracks).push(Arc::downgrade(&track));
        drop(on_end);
        let mut tracks = lock(&TRACKS);
        tracks.retain(|_, track| track.strong_count() > 0);
        tracks.insert(track.id, Arc::downgrade(&track));
        track
    }

    pub fn by_id(id: &MediaStreamId) -> Option<Arc<Self>> {
        lock(&TRACKS).get(id)?.upgrade()
    }

    /// Another one that can be turned off and stopped by itself.
    pub fn fork(&self) -> Arc<Self> {
        let source = self.source();
        // That one is never fed.
        let fork = Self::new(&source.unwrap_or_else(|| {
            let source = Source::new(self.kind);
            source.end();
            source
        }));
        fork.enable(self.is_enabled());
        fork
    }

    pub fn id(&self) -> MediaStreamId {
        self.id
    }

    pub fn kind(&self) -> MediaStreamType {
        self.kind
    }

    pub fn source(&self) -> Option<Arc<Source>> {
        lock(&self.source).clone()
    }

    /// Of the last picture, if there was one.
    pub fn size(&self) -> Option<(u32, u32)> {
        *lock(&self.source()?.size)
    }

    pub fn is_enabled(&self) -> bool {
        self.is_enabled.load(Ordering::Relaxed)
    }

    pub fn enable(&self, is_enabled: bool) {
        self.is_enabled.store(is_enabled, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        if lock(&self.source).take().is_some() {
            self.for_listeners(|listener| listener.end());
        }
    }

    pub fn has_stopped(&self) -> bool {
        lock(&self.source).is_none()
    }

    /// Goes on for as long as the listener is there, which always hears of the end.
    pub fn lead_to(&self, listener: Weak<dyn Listener>) {
        // Who stops this looks for the listeners after that, and can't get in between.
        let source = lock(&self.source);
        if source.is_some() {
            lock(&self.listeners).push(listener);
            return;
        }
        drop(source);
        if let Some(listener) = listener.upgrade() {
            listener.end();
        }
    }

    fn for_listeners(&self, action: impl Fn(&dyn Listener)) {
        let listeners: Vec<_> = {
            let mut listeners = lock(&self.listeners);
            listeners.retain(|listener| listener.strong_count() > 0);
            listeners.iter().filter_map(Weak::upgrade).collect()
        };
        for listener in listeners {
            action(&*listener);
        }
    }
}

/// How much sound can wait for a page's graph or for the speakers. More would only make it late.
const MOST_WAITING: Duration = Duration::from_millis(150);
/// How much has to wait at first, because it doesn't come evenly.
const LEAST_WAITING: Duration = Duration::from_millis(30);

fn samples_in(time: Duration, rate: u32) -> usize {
    (time.as_secs_f64() * f64::from(rate)) as usize
}

/// Gives the sound of a track to an `AudioContext`.
pub struct Ear(Arc<Heard>);

struct Heard(Mutex<Hearing>);

struct Hearing {
    rate: u32,
    converter: Converter,
    waiting: VecDeque<[f32; 2]>,
    /// Not while the first samples gather.
    is_flowing: bool,
}

impl Ear {
    /// Stays silent if there is no such track.
    pub fn new(id: &MediaStreamId, rate: f32) -> Self {
        let rate = rate.round() as u32;
        let heard = Arc::new(Heard(Mutex::new(Hearing {
            rate,
            converter: Converter::new(rate),
            waiting: VecDeque::new(),
            is_flowing: false,
        })));
        if let Some(track) = Track::by_id(id) {
            let listener: Weak<Heard> = Arc::downgrade(&heard);
            track.lead_to(listener);
        }
        Self(heard)
    }
}

impl Listener for Heard {
    fn hear(&self, sound: &[[f32; 2]]) {
        let hearing = &mut *lock(&self.0);
        let samples = Samples {
            values: sound.as_flattened().to_vec(),
            channels: 2,
            rate: RATE,
        };
        hearing.waiting.extend(hearing.converter.convert(&samples));
        let most = samples_in(MOST_WAITING, hearing.rate);
        let late = hearing.waiting.len().saturating_sub(most);
        hearing.waiting.drain(..late);
        hearing.is_flowing |= hearing.waiting.len() >= samples_in(LEAST_WAITING, hearing.rate);
    }
}

impl AudioStreamReader for Ear {
    fn pull(&self) -> Block {
        let hearing = &mut *lock(&self.0.0);
        if !hearing.is_flowing || hearing.waiting.len() < FRAMES_PER_BLOCK_USIZE {
            hearing.is_flowing = false;
            return Block::default();
        }
        let mut values = vec![0.; 2 * FRAMES_PER_BLOCK_USIZE];
        let (left, right) = values.split_at_mut(FRAMES_PER_BLOCK_USIZE);
        let samples = hearing.waiting.drain(..FRAMES_PER_BLOCK_USIZE);
        for ((left, right), sample) in left.iter_mut().zip(right).zip(samples) {
            [*left, *right] = sample;
        }
        Block::for_vec(values)
    }

    fn start(&self) {}

    fn stop(&self) {}
}

/// Takes what a page's own graph makes for the tracks of a source. The first one may have stopped while
/// its copies go on.
pub struct Socket {
    pub source: Arc<Source>,
    /// Only so that the page can find it.
    pub first: Arc<Track>,
}

impl MediaSocket for Socket {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl MallocSizeOf for Socket {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        0
    }
}

/// Plays tracks in an `<audio>` or a `<video>`.
pub struct Player(Arc<Shared>);

struct Shared {
    page: ClientContextId,
    events: GenericCallback<PlayerEvent>,
    renderer: Option<Renderer>,
    voice: Route,
    counts: Arc<Counts>,
    state: Mutex<State>,
}

struct State {
    is_closed: bool,
    wants_to_play: bool,
    is_suspended: bool,
    is_silenced: bool,
    is_muted: bool,
    volume: f64,
    converter: Converter,
    pushed: u64,
    /// What it plays.
    feeds: Vec<Arc<Feed>>,
    /// What it plays once all tracks are named.
    next: Vec<Arc<Feed>>,
    /// The next picture is shown in any case.
    wants_picture: bool,
    /// Whether all tracks are there.
    is_complete: bool,
    /// The page knows what there is.
    is_known: bool,
    /// How long it has played until the last change, and when that was.
    played: Duration,
    since: Option<Instant>,
    reported: Instant,
}

/// Brings one track to a player, for as long as that has it.
struct Feed {
    player: Weak<Shared>,
    track: MediaStreamId,
    kind: MediaStreamType,
    is_over: AtomicBool,
    /// Sound that waits for that of the other tracks.
    waiting: Mutex<VecDeque<[f32; 2]>>,
}

impl Listener for Feed {
    fn hear(&self, sound: &[[f32; 2]]) {
        if let Some(player) = self.player.upgrade() {
            player.hear(self, sound);
        }
    }

    fn see(&self, picture: &Frame) {
        if let Some(player) = self.player.upgrade() {
            player.see(picture);
        }
    }

    fn end(&self) {
        self.is_over.store(true, Ordering::Relaxed);
        if let Some(player) = self.player.upgrade() {
            player.look_for_end(self.kind);
        }
    }
}

fn has(feeds: &[Arc<Feed>], kind: MediaStreamType) -> bool {
    feeds.iter().any(|feed| feed.kind == kind)
}

impl State {
    fn is_over(&self) -> bool {
        (self.feeds.iter()).all(|feed| feed.is_over.load(Ordering::Relaxed))
    }

    fn is_running(&self) -> bool {
        self.wants_to_play && !self.is_suspended && self.is_known && !self.is_over()
    }

    /// All tracks together, as far as all have something. One that is too late is silent.
    fn mix(&self) -> Vec<[f32; 2]> {
        let mut waiting: Vec<_> = (self.feeds.iter())
            .filter(|feed| {
                feed.kind == MediaStreamType::Audio && !feed.is_over.load(Ordering::Relaxed)
            })
            .map(|feed| lock(&feed.waiting))
            .collect();
        let lengths = || waiting.iter().map(|sound| sound.len());
        let late = lengths().max().unwrap_or(0);
        let late = late.saturating_sub(samples_in(LEAST_WAITING, RATE));
        let count = lengths().min().unwrap_or(0).max(late);
        let mut mixed = vec![[0.; 2]; count];
        for sound in &mut waiting {
            let count = count.min(sound.len());
            for (all, one) in mixed.iter_mut().zip(sound.drain(..count)) {
                all[0] += one[0];
                all[1] += one[1];
            }
        }
        mixed
    }

    fn position(&self) -> Duration {
        self.played + self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

/// How often a page hears how far a player is.
const REPORT: Duration = Duration::from_millis(100);

static PLAYERS: Mutex<Vec<Weak<Shared>>> = Mutex::new(vec![]);

fn players() -> Vec<Arc<Shared>> {
    let mut players = lock(&PLAYERS);
    players.retain(|player| player.strong_count() > 0);
    players.iter().filter_map(Weak::upgrade).collect()
}

/// As for the players of files.
pub(crate) fn suspend_all(page: ClientContextId, is_suspended: bool) {
    for player in players().iter().filter(|player| player.page == page) {
        player.change(|state| state.is_suspended = is_suspended);
    }
}

pub(crate) fn connect(id: usize, wire: &Wire) {
    let players = players();
    if let Some(player) = players.iter().find(|it| Arc::as_ptr(it).addr() == id) {
        player.voice.change(Box::new(wire.take_over()));
        player.change(|state| {
            state.pushed = 0;
            state.converter = Converter::new(player.voice.rate());
        });
        player.voice.play(lock(&player.state).is_running());
    }
}

impl Shared {
    fn send(&self, event: PlayerEvent) {
        let _ = self.events.send(event);
    }

    fn change(&self, action: impl FnOnce(&mut State)) {
        let mut state = lock(&self.state);
        action(&mut state);
        let is_running = state.is_running();
        if is_running != state.since.is_some() {
            state.played = state.position();
            state.since = is_running.then(Instant::now);
            self.voice.play(is_running);
        }
        let is_silent = state.is_muted || state.is_silenced;
        let volume = if is_silent { 0. } else { state.volume };
        self.voice.set_volume(volume as f32);
    }

    fn describe(&self, width: u32, height: u32) {
        let (has_sound, has_video) = {
            let mut state = lock(&self.state);
            if std::mem::replace(&mut state.is_known, true) {
                return;
            }
            let has = |kind| has(&state.feeds, kind);
            (has(MediaStreamType::Audio), has(MediaStreamType::Video))
        };
        let names = |exists: bool| Vec::from_iter(exists.then(String::new));
        self.send(PlayerEvent::MetadataUpdated(Metadata {
            duration: None,
            width,
            height,
            format: String::new(),
            is_seekable: false,
            video_tracks: names(has_video),
            audio_tracks: names(has_sound),
            is_live: true,
            title: None,
        }));
        self.change(|_| {});
        self.report_state();
    }

    fn report_state(&self) {
        let state = lock(&self.state);
        if state.is_known {
            self.send(PlayerEvent::StateChanged(if state.wants_to_play {
                PlaybackState::Playing
            } else {
                PlaybackState::Paused
            }));
        }
    }

    fn report_position(&self, state: &mut State) {
        if state.is_running() && state.reported.elapsed() >= REPORT {
            state.reported = Instant::now();
            self.send(PlayerEvent::PositionChanged(state.position().as_secs_f64()));
        }
    }

    fn hear(&self, feed: &Feed, sound: &[[f32; 2]]) {
        let mut state = lock(&self.state);
        self.report_position(&mut state);
        if !state.is_running() {
            lock(&feed.waiting).clear();
            return;
        }
        lock(&feed.waiting).extend(sound);
        let sound = state.mix();
        let rate = self.voice.rate();
        let waiting = state.pushed.saturating_sub(self.voice.taken()) as usize;
        if sound.is_empty() || waiting > samples_in(MOST_WAITING, rate) {
            return;
        }
        let mut samples = state.converter.convert(&Samples {
            values: sound.as_flattened().to_vec(),
            channels: 2,
            rate: RATE,
        });
        if waiting == 0 {
            samples.splice(..0, vec![[0.; 2]; samples_in(LEAST_WAITING, rate)]);
        }
        state.pushed += samples.len() as u64;
        self.voice.push(samples);
    }

    fn see(&self, picture: &Frame) {
        let Some(renderer) = &self.renderer else {
            return;
        };
        {
            let state = lock(&self.state);
            if !state.wants_picture && !state.is_running() {
                return;
            }
        }
        if let Some(frame) = video_frame(picture.width, picture.height, picture.pixels.clone()) {
            let mut renderer = lock(renderer);
            // As in the player for files.
            if lock(&self.state).is_closed {
                return;
            }
            self.counts.all.fetch_add(1, Ordering::Relaxed);
            renderer.render(frame);
            drop(renderer);
            lock(&self.state).wants_picture = false;
            self.describe(picture.width, picture.height);
            self.send(PlayerEvent::VideoFrameUpdated);
            self.report_position(&mut lock(&self.state));
        }
    }

    /// After the track with the pictures, the page looks for another one.
    fn look_for_end(&self, kind: MediaStreamType) {
        let mut is_over = false;
        self.change(|state| {
            is_over = (state.is_over() || kind == MediaStreamType::Video)
                && state.is_complete
                && !state.is_closed;
        });
        if is_over {
            self.send(PlayerEvent::EndOfStream);
        }
    }
}

impl Player {
    pub fn new(
        page: ClientContextId,
        events: GenericCallback<PlayerEvent>,
        renderer: Option<Renderer>,
        wire: Option<Wire>,
    ) -> Self {
        let voice = match wire {
            Some(wire) => Box::new(wire.take_over()),
            None => voice::open(),
        };
        let shared = Arc::new(Shared {
            page,
            events,
            renderer,
            state: Mutex::new(State {
                is_closed: false,
                wants_to_play: false,
                is_suspended: false,
                is_silenced: false,
                is_muted: false,
                volume: 1.,
                converter: Converter::new(voice.rate()),
                pushed: 0,
                feeds: vec![],
                next: vec![],
                wants_picture: true,
                is_complete: false,
                is_known: false,
                played: Duration::ZERO,
                since: None,
                reported: Instant::now(),
            }),
            voice: Route::new(voice),
            counts: Arc::default(),
        });
        lock(&PLAYERS).push(Arc::downgrade(&shared));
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
        if is_new {
            self.0.report_state();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.0.change(|state| {
            state.is_closed = true;
            state.wants_to_play = false;
        });
        self.0.voice.clear();
    }
}

impl MallocSizeOf for Player {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        0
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

/// There is nothing before or after now, so what has to do with that does nothing.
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
        !lock(&self.0.state).wants_to_play
    }

    fn can_resume(&self) -> bool {
        !lock(&self.0.state).is_closed
    }

    fn stop(&self) -> Result<(), PlayerError> {
        self.pause()
    }

    fn seek(&self, _: f64) -> Result<(), PlayerError> {
        Err(PlayerError::NonSeekableStream)
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        vec![]
    }

    fn set_mute(&self, is_muted: bool) -> Result<(), PlayerError> {
        self.0.change(|state| state.is_muted = is_muted);
        Ok(())
    }

    fn muted(&self) -> bool {
        lock(&self.0.state).is_muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        self.0.change(|state| state.volume = volume.clamp(0., 1.));
        Ok(())
    }

    fn volume(&self) -> f64 {
        lock(&self.0.state).volume
    }

    fn set_input_size(&self, _: u64) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_seekable(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, _: f64) -> Result<(), PlayerError> {
        Ok(())
    }

    fn playback_rate(&self) -> f64 {
        1.
    }

    fn push_data(&self, _: Vec<u8>) -> Result<(), PlayerError> {
        Err(PlayerError::BufferPushFailed)
    }

    /// The stream has no tracks, for now.
    fn end_of_stream(&self) -> Result<(), PlayerError> {
        self.0.change(|state| state.feeds.clear());
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        vec![]
    }

    /// Like other browsers, only plays the first picture track, but all that can be heard. Each time
    /// that the tracks of the stream change, this is called for all of them again.
    fn set_stream(&self, id: &MediaStreamId, is_last: bool) -> Result<(), PlayerError> {
        let track = Track::by_id(id);
        if let Some(track) = track.filter(|track| !track.has_stopped()) {
            let is_video = track.kind() == MediaStreamType::Video;
            let mut new: Option<Weak<Feed>> = None;
            self.0.change(|state| {
                if is_video && has(&state.next, MediaStreamType::Video) {
                    return;
                }
                let old = state.feeds.iter().find(|feed| feed.track == *id).cloned();
                let feed = old.unwrap_or_else(|| {
                    state.wants_picture |= is_video;
                    let feed = Arc::new(Feed {
                        player: Arc::downgrade(&self.0),
                        track: *id,
                        kind: track.kind(),
                        is_over: AtomicBool::new(false),
                        waiting: Mutex::default(),
                    });
                    new = Some(Arc::downgrade(&feed));
                    feed
                });
                state.next.push(feed);
            });
            if let Some(listener) = new {
                track.lead_to(listener);
            }
        }
        if is_last {
            self.0.change(|state| {
                state.feeds = std::mem::take(&mut state.next);
                state.is_complete = true;
            });
            let has_video = has(&lock(&self.0.state).feeds, MediaStreamType::Video);
            // Otherwise the first picture says how large it is.
            if !has_video || self.0.renderer.is_none() {
                self.0.describe(0, 0);
            }
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn loudest(ear: &Ear) -> f32 {
        let mut block = ear.pull();
        if block.is_empty() {
            return 0.;
        }
        block.interleave().into_iter().fold(0., f32::max)
    }

    #[test]
    fn a_track_can_be_turned_off_and_stopped_alone() {
        let source = Source::new(MediaStreamType::Audio);
        let one = Track::new(&source);
        let other = one.fork();
        let ears = [&one, &other].map(|track| Ear::new(&track.id(), 48_000.));
        let sound = vec![[0.5; 2]; 4800];
        source.push_sound(&sound);
        assert_eq!(ears.each_ref().map(loudest), [0.5; 2]);

        one.enable(false);
        // What came before is late by now.
        (0..2).for_each(|_| source.push_sound(&sound));
        assert_eq!(ears.each_ref().map(loudest), [0., 0.5]);

        other.stop();
        assert!(other.has_stopped() && !one.has_stopped());
        // Nothing comes from it any more, although the source goes on.
        let waiting = lock(&ears[1].0.0).waiting.len();
        source.push_sound(&sound[..480]);
        assert_eq!(lock(&ears[1].0.0).waiting.len(), waiting);
        assert!(other.fork().has_stopped());
        source.end();
        assert!(one.has_stopped());
        // Who comes too late still hears that it's over.
        struct Ended(AtomicBool);
        impl Listener for Ended {
            fn end(&self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let late = Arc::new(Ended(AtomicBool::new(false)));
        let listener: Weak<Ended> = Arc::downgrade(&late);
        one.lead_to(listener);
        assert!(late.0.load(Ordering::Relaxed));
        assert!(Track::new(&source).has_stopped());
    }

    #[test]
    fn what_waits_for_a_graph_has_an_end() {
        let source = Source::new(MediaStreamType::Audio);
        let track = Track::new(&source);
        let ear = Ear::new(&track.id(), 24_000.);
        assert_eq!(loudest(&ear), 0.);
        for _ in 0..100 {
            source.push_sound(&[[0.5; 2]; 4800]);
        }
        let waiting = lock(&ear.0.0).waiting.len();
        assert_eq!(waiting, samples_in(MOST_WAITING, 24_000));
        // Nobody keeps the source but its tracks.
        let gone = Arc::downgrade(&source);
        drop(source);
        assert!(gone.upgrade().is_some());
        track.stop();
        assert!(gone.upgrade().is_none());
    }
}
