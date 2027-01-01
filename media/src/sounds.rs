//! Carries the sound of a page process to the browser process, which plays it. Page processes can't
//! reach the speakers themselves. They only send numbers, and only hear how many were played.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::mem::replace;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use log::warn;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender, TryReceiveError};

use crate::decoders::{DecoderProcess, End, Open};
#[cfg(target_os = "linux")]
use crate::openh264;
use crate::speakers;
use crate::voice::Voice;

/// Samples per second, everywhere. The systems convert it for their speakers.
pub const RATE: u32 = 48_000;

/// What a page process may ask for. It chooses the numbers of its sounds itself.
#[derive(Debug, Deserialize, Serialize)]
pub enum Request {
    /// Left and right take turns.
    Samples(u32, Vec<f32>),
    Play(u32, bool),
    /// Drops what wasn't played yet. The second number comes back with the reports from then on.
    Clear(u32, u64),
    Volume(u32, f32),
    Close(u32),
    /// Connects a decoder of the system. See [`crate::decoders`].
    Decode(Open),
    /// Only makes the browser process look whether the page process has ended.
    Wake,
}

/// How far a sound is.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub id: u32,
    /// The number from the last `Clear`.
    pub round: u64,
    /// How many samples the system took since then.
    pub taken: u64,
    /// How many of them were already heard.
    pub heard: u64,
    /// How often the system wanted samples and there weren't enough.
    pub missed: u64,
}

pub type Report = Vec<Progress>;

/// How often a page process hears how far its sounds are.
const REPORT: Duration = Duration::from_millis(20);
/// For one process.
const MOST_SOUNDS: usize = 64;
/// How many decoders one process can wait for.
const MOST_REQUESTS: usize = 16;
/// The most that one sound can have waiting, which is two seconds.
const MOST_WAITING: usize = 2 * RATE as usize;
/// How often the decoder process of one page process may crash. After that it gets no other one.
const MOST_CRASHES: usize = 5;

/// The browser sends this to a new page process.
#[derive(Deserialize, Serialize)]
pub struct Sounds {
    requests: GenericSender<Request>,
    /// Empty once [`Self::start`] was called.
    reports: RefCell<Option<GenericReceiver<Report>>>,
    #[cfg(target_os = "linux")]
    has_openh264: bool,
}

/// Belongs to a page process in the browser process, and is dropped when that ends. The channel
/// alone can't tell, because other processes can have its end too.
pub struct Ending {
    /// Which process it belongs to, for [`silence`] and [`is_heard`].
    pub process: u64,
    has_ended: Arc<AtomicBool>,
    requests: GenericSender<Request>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        self.has_ended.store(true, Ordering::Relaxed);
        // A hacked page can have filled the channel, and then this waits. Here, that would hold up
        // all pages.
        let requests = self.requests.clone();
        let _ = thread::Builder::new().spawn(move || requests.send(Request::Wake));
    }
}

impl Sounds {
    pub fn new() -> Option<(Self, Ending)> {
        static PROCESSES: AtomicU64 = AtomicU64::new(0);
        let (requests, for_browser) = generic_channel::channel()?;
        let (reports, for_page) = generic_channel::channel()?;
        let process = PROCESSES.fetch_add(1, Ordering::Relaxed);
        let has_ended = Arc::<AtomicBool>::default();
        let ending = Ending {
            process,
            has_ended: has_ended.clone(),
            requests: requests.clone(),
        };
        thread::Builder::new()
            .name("PageSounds".to_owned())
            .spawn(move || serve(process, &for_browser, &reports, &has_ended))
            .ok()?;
        Some((
            Self {
                requests,
                reports: RefCell::new(Some(for_page)),
                #[cfg(target_os = "linux")]
                has_openh264: openh264::is_on(),
            },
            ending,
        ))
    }

    /// Only for the page process.
    pub fn start(&self) {
        #[cfg(target_os = "linux")]
        openh264::switch(self.has_openh264);
        if let Some(reports) = self.reports.take() {
            let heard = Heard::default();
            let page = Page {
                requests: Mutex::new(self.requests.clone()),
                heard: heard.clone(),
                reports: Mutex::new(Some(reports)),
            };
            let _ = PAGE.set(page);
        }
    }
}

static LISTENER: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// Calls this each time a page process begins to be heard, or ends. Call it once, before the first tab.
pub fn listen(listener: impl Fn() + Send + Sync + 'static) {
    let _ = LISTENER.set(Box::new(listener));
}

fn tell() {
    if let Some(listener) = LISTENER.get() {
        listener();
    }
}

/// From now on, nothing is heard of these page processes, but of all others. They don't get to know.
pub fn silence(processes: BTreeSet<u64>) {
    speakers::mixer().silenced = processes;
}

/// Whether a page process plays something that isn't silence. It counts too if it was silenced.
pub fn is_heard(process: u64) -> bool {
    speakers::mixer().is_heard(process)
}

/// Does what one page process asks for, until it ends.
fn serve(
    process: u64,
    requests: &GenericReceiver<Request>,
    reports: &GenericSender<Report>,
    has_ended: &AtomicBool,
) {
    let mut reported = Instant::now();
    let mut is_playing = false;
    let mut is_heard = false;
    let mut decoders = None;
    while !has_ended.load(Ordering::Relaxed) {
        let request = if is_playing {
            requests.try_recv_timeout(REPORT)
        } else {
            requests.recv().map_err(TryReceiveError::ReceiveError)
        };
        match request {
            // These can wait for long, and only a hacked page sends large ones.
            Ok(Request::Decode(request)) if !request.is_small() => {}
            Ok(Request::Decode(request)) => {
                if decoders.is_none() {
                    decoders = open_decoders();
                }
                // A page that asks for too many at once doesn't get them.
                let result = decoders.as_ref().map(|decoders| decoders.try_send(request));
                if let Some(Err(TrySendError::Disconnected(_))) = result {
                    decoders = None;
                }
            }
            // The rest wouldn't be kept, and all sounds would wait while it's let go.
            Ok(Request::Samples(id, samples)) if samples.len() > 2 * MOST_WAITING => {
                let samples = samples[..2 * MOST_WAITING].to_vec();
                speakers::mixer().apply(process, Request::Samples(id, samples));
            }
            Ok(request) => speakers::mixer().apply(process, request),
            Err(TryReceiveError::Empty) => {}
            Err(TryReceiveError::ReceiveError(_)) => break,
        }
        let mixer = speakers::mixer();
        let report = mixer.report(process);
        let was_heard = replace(&mut is_heard, mixer.is_heard(process));
        drop(mixer);
        if is_heard != was_heard {
            tell();
        }
        is_playing = !report.is_empty();
        if is_playing && reported.elapsed() >= REPORT {
            reported = Instant::now();
            if reports.send(report).is_err() {
                break;
            }
        }
    }
    speakers::mixer().forget(process);
    if is_heard {
        tell();
    }
}

/// Starting the decoder process can take long, and the sounds mustn't wait for that. So this has a
/// thread, which also has to go on while the process runs: Linux ends the process together with it.
/// `None` if there can't be another thread.
fn open_decoders() -> Option<SyncSender<Open>> {
    let (sender, requests) = mpsc::sync_channel::<Open>(MOST_REQUESTS);
    let run = move || {
        let mut decoders: Option<DecoderProcess> = None;
        let mut crashes = 0;
        for request in requests {
            #[cfg(target_os = "linux")]
            if !openh264::is_on() {
                decoders = None;
            }
            if let Some(end) = decoders.as_ref().and_then(DecoderProcess::end) {
                crashes += usize::from(end == End::Crash);
                decoders = None;
            }
            if decoders.is_none() && crashes < MOST_CRASHES {
                match DecoderProcess::start() {
                    Ok(new) => decoders = Some(new),
                    Err(error) => {
                        warn!("The system's decoders can't be used: {error}");
                        // Without the library, there was no process.
                        crashes += usize::from(error.kind() != ErrorKind::NotFound);
                    }
                }
            }
            // If it has just ended, the page asks again.
            if let Some(end) = decoders.as_mut().and_then(|process| process.open(request)) {
                crashes += usize::from(end == End::Crash);
                decoders = None;
            }
        }
    };
    thread::Builder::new()
        .name("PageDecoders".to_owned())
        .spawn(run)
        .ok()?;
    Some(sender)
}

/// Everything that is played now, by all page processes.
#[derive(Default)]
pub struct Mixer {
    sounds: BTreeMap<(u64, u32), Sound>,
    /// What each process plays, left and right.
    outputs: BTreeMap<u64, [Output; 2]>,
    /// The person has turned these off.
    silenced: BTreeSet<u64>,
    /// When each process was loud enough to be heard, the last time.
    loud: BTreeMap<u64, Instant>,
    taps: BTreeMap<u64, Tapped>,
    /// Only here so that `fill` needs no new memory each time.
    sums: Vec<[f32; 2]>,
}

/// Gets a copy of what one page process plays, to take it out of what the microphone hears. The process
/// gets nothing of what others play.
pub struct Tap(u64);

struct Tapped {
    process: u64,
    /// For one ear. The microphone hasn't asked for them yet.
    samples: std::collections::VecDeque<f32>,
    /// When the last one of them is heard.
    end: Instant,
}

impl Tap {
    pub fn new(process: u64) -> Self {
        static TAPS: AtomicU64 = AtomicU64::new(0);
        let number = TAPS.fetch_add(1, Ordering::Relaxed);
        let tapped = Tapped {
            process,
            samples: Default::default(),
            end: Instant::now(),
        };
        speakers::mixer().taps.insert(number, tapped);
        Self(number)
    }

    /// What was played while the microphone heard the newest `count` samples, or a bit later.
    pub fn take(&self, count: usize) -> Vec<f32> {
        let mut mixer = speakers::mixer();
        let tapped = mixer.taps.get_mut(&self.0);
        tapped.map_or_else(Vec::new, |tapped| tapped.take(count, Instant::now()))
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        speakers::mixer().taps.remove(&self.0);
    }
}

impl Tapped {
    /// The speakers' clock and the microphone's aren't the same. Small differences don't matter, and
    /// each jump takes a moment to get used to.
    const SLACK: usize = RATE as usize / 25;

    fn add(&mut self, sums: &[[f32; 2]]) {
        let start = self.samples.len().saturating_sub(sums.len());
        for (sample, [left, right]) in self.samples.range_mut(start..).zip(sums) {
            *sample += (left + right) / 2.;
        }
    }

    fn take(&mut self, count: usize, now: Instant) -> Vec<f32> {
        // These can't be in what the microphone heard until now.
        let later = self.end.saturating_duration_since(now).as_secs_f64() * f64::from(RATE);
        let fitting = count + later as usize;
        if self.samples.len() > fitting + Self::SLACK {
            self.samples.drain(..self.samples.len() - fitting);
        }
        let mut taken: Vec<_> = (self.samples)
            .drain(..count.min(self.samples.len()))
            .collect();
        taken.resize(count, 0.);
        taken
    }
}

/// Takes out what doesn't move. That can't be heard, but it would leave no room for the sound of
/// other pages.
#[derive(Default)]
struct Output {
    before: f32,
    result: f32,
}

impl Output {
    fn next(&mut self, value: f32) -> f32 {
        /// Only weakens what is far below the lowest tones that people hear.
        const KEPT: f32 = 0.999;
        let value = value.clamp(-1., 1.);
        self.result = value - self.before + KEPT * self.result;
        self.before = value;
        self.result.clamp(-1., 1.)
    }
}

#[derive(Default)]
struct Sound {
    waiting: std::collections::VecDeque<[f32; 2]>,
    is_playing: bool,
    volume: f32,
    round: u64,
    /// How many samples the system took since the last `Clear`.
    taken: u64,
    /// When that was, and how long it takes until they are heard.
    since: Option<(Instant, Duration)>,
    missed: u64,
}

impl Sound {
    /// How many samples were already heard, and not only given to the system.
    fn heard(&self) -> u64 {
        let Some((taken_at, delay)) = self.since else {
            return self.taken;
        };
        let missing = delay.saturating_sub(taken_at.elapsed()).as_secs_f64() * f64::from(RATE);
        self.taken.saturating_sub(missing as u64)
    }
}

impl Mixer {
    fn apply(&mut self, process: u64, request: Request) {
        let (Request::Samples(id, _)
        | Request::Play(id, _)
        | Request::Clear(id, _)
        | Request::Volume(id, _)
        | Request::Close(id)) = request
        else {
            return;
        };
        let key = (process, id);
        if !self.sounds.contains_key(&key) && self.of(process).count() >= MOST_SOUNDS {
            return;
        }
        if matches!(request, Request::Close(_)) {
            self.sounds.remove(&key);
            return;
        }
        let sound = self.sounds.entry(key).or_insert_with(|| Sound {
            volume: 1.,
            ..Sound::default()
        });
        match request {
            Request::Samples(_, samples) => {
                let space = MOST_WAITING.saturating_sub(sound.waiting.len());
                sound
                    .waiting
                    .extend(samples.as_chunks().0.iter().take(space));
            }
            Request::Play(_, is_playing) => {
                sound.is_playing = is_playing;
                if is_playing {
                    speakers::wake();
                }
            }
            Request::Clear(_, round) => {
                sound.waiting.clear();
                (sound.round, sound.taken, sound.since) = (round, 0, None);
            }
            Request::Volume(_, volume) => {
                sound.volume = if volume.is_finite() {
                    volume.clamp(0., 1.)
                } else {
                    0.
                };
            }
            Request::Close(_) | Request::Decode(_) | Request::Wake => {}
        }
    }

    fn of(&self, process: u64) -> impl Iterator<Item = (u32, &Sound)> {
        let sounds = self.sounds.range((process, 0)..=(process, u32::MAX));
        sounds.map(|(&(_, id), sound)| (id, sound))
    }

    fn report(&self, process: u64) -> Report {
        let playing = self.of(process).filter(|(_, sound)| sound.is_playing);
        let progress = |(id, sound): (u32, &Sound)| Progress {
            id,
            round: sound.round,
            taken: sound.taken,
            heard: sound.heard(),
            missed: sound.missed,
        };
        playing.map(progress).collect()
    }

    fn forget(&mut self, process: u64) {
        self.sounds.retain(|&(owner, _), _| owner != process);
        self.outputs.remove(&process);
        self.loud.remove(&process);
    }

    fn is_heard(&self, process: u64) -> bool {
        /// Speech and music have short breaks.
        const BREAK: Duration = Duration::from_secs(2);
        let is_loud = (self.loud.get(&process)).is_some_and(|loud| loud.elapsed() < BREAK);
        is_loud && self.of(process).any(|(_, sound)| sound.is_playing)
    }

    pub fn is_playing(&self) -> bool {
        self.sounds.values().any(|sound| sound.is_playing)
    }

    /// Takes the next samples of all sounds that play. They are heard after `delay`.
    pub fn fill(&mut self, output: &mut [f32], delay: Duration) {
        output.fill(0.);
        // Numbers from a page can be anything, and must only change its own sound.
        let limit = |value: f32| {
            if value.is_finite() {
                value.clamp(-1., 1.)
            } else {
                0.
            }
        };
        let (frames, _) = output.as_chunks_mut::<2>();
        let length = Duration::from_secs_f64(frames.len() as f64 / f64::from(RATE));
        for tapped in self.taps.values_mut() {
            // Nobody takes them any more.
            if tapped.samples.len() > MOST_WAITING {
                tapped.samples.clear();
            }
            let samples = tapped.samples.len() + frames.len();
            tapped.samples.resize(samples, 0.);
            tapped.end = Instant::now() + delay + length;
        }
        let playing = self.sounds.iter_mut().filter(|(_, sound)| sound.is_playing);
        let mut playing = playing.peekable();
        while let Some(&(&(process, _), _)) = playing.peek() {
            self.sums.clear();
            self.sums.resize(frames.len(), [0.; 2]);
            while let Some((_, sound)) = playing.next_if(|((owner, _), _)| *owner == process) {
                let count = frames.len().min(sound.waiting.len());
                for (sum, sample) in self.sums.iter_mut().zip(sound.waiting.drain(..count)) {
                    sum[0] += limit(sample[0] * sound.volume);
                    sum[1] += limit(sample[1] * sound.volume);
                }
                if count > 0 {
                    sound.taken += count as u64;
                    sound.since = Some((Instant::now(), delay));
                }
                if count < frames.len() {
                    sound.missed += 1;
                }
            }
            /// Nobody hears less than this.
            const QUIET: f32 = 0.001;
            if self.sums.iter().flatten().any(|sum| sum.abs() > QUIET) {
                self.loud.insert(process, Instant::now());
            }
            // The process doesn't get to know that it was silenced.
            let taps = self.taps.values_mut();
            for tapped in taps.filter(|tapped| tapped.process == process) {
                tapped.add(&self.sums);
            }
            if self.silenced.contains(&process) {
                self.sums.fill([0.; 2]);
            }
            let [left, right] = self.outputs.entry(process).or_default();
            for (frame, sum) in frames.iter_mut().zip(&self.sums) {
                frame[0] += left.next(sum[0]);
                frame[1] += right.next(sum[1]);
            }
        }
        for value in output {
            *value = value.clamp(-1., 1.);
        }
    }
}

/// How far each sound is, and when the browser said so.
type Heard = Arc<Mutex<BTreeMap<u32, (Progress, Instant)>>>;

struct Page {
    requests: Mutex<GenericSender<Request>>,
    heard: Heard,
    /// Empty once the first sound was opened.
    reports: Mutex<Option<GenericReceiver<Report>>>,
}

static PAGE: OnceLock<Page> = OnceLock::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Page {
    fn send(&self, request: Request) {
        let _ = lock(&self.requests).send(request);
    }

    fn listen(&self) {
        let Some(reports) = lock(&self.reports).take() else {
            return;
        };
        let heard = self.heard.clone();
        thread::spawn(move || {
            while let Ok(report) = reports.recv() {
                let mut heard = lock(&heard);
                for progress in report {
                    heard.insert(progress.id, (progress, Instant::now()));
                }
            }
        });
    }
}

/// A sound of this page process.
pub struct PageSound {
    page: &'static Page,
    id: u32,
    state: Mutex<PageState>,
}

struct PageState {
    /// The browser only hears of a sound once there is something to hear.
    is_open: bool,
    round: u64,
    pushed: u64,
    is_playing: bool,
    volume: f32,
}

/// Asks the browser process to connect a decoder. `None` if this isn't a page process.
pub fn open_decoder(request: Open) -> Option<()> {
    PAGE.get()?.send(Request::Decode(request));
    Some(())
}

/// `None` if this isn't a page process.
pub fn open() -> Option<Box<dyn Voice>> {
    static IDS: AtomicU32 = AtomicU32::new(0);
    let page = PAGE.get()?;
    page.listen();
    let id = IDS.fetch_add(1, Ordering::Relaxed);
    let state = PageState {
        is_open: false,
        round: 0,
        pushed: 0,
        is_playing: false,
        volume: 1.,
    };
    Some(Box::new(PageSound {
        page,
        id,
        state: Mutex::new(state),
    }))
}

impl PageSound {
    /// How far it is now, from the last report and the time since then.
    fn since_report(&self, count: impl Fn(&Progress) -> u64) -> u64 {
        let state = lock(&self.state);
        let Some((progress, since)) = lock(&self.page.heard).get(&self.id).copied() else {
            return 0;
        };
        if progress.round != state.round {
            return 0;
        }
        // Not if the speakers didn't start yet or the browser stopped sending reports.
        let is_moving = state.is_playing && count(&progress) > 0;
        let passed = if is_moving {
            since.elapsed().min(2 * REPORT)
        } else {
            Duration::ZERO
        };
        let passed = (passed.as_secs_f64() * f64::from(RATE)) as u64;
        (count(&progress) + passed).min(state.pushed)
    }
}

impl Voice for PageSound {
    fn rate(&self) -> u32 {
        RATE
    }

    fn push(&self, samples: Vec<[f32; 2]>) {
        let mut state = lock(&self.state);
        state.pushed += samples.len() as u64;
        if !std::mem::replace(&mut state.is_open, true) {
            self.page.send(Request::Clear(self.id, state.round));
            self.page.send(Request::Volume(self.id, state.volume));
            self.page.send(Request::Play(self.id, state.is_playing));
        }
        self.page
            .send(Request::Samples(self.id, samples.into_flattened()));
    }

    fn play(&self, is_playing: bool) {
        let mut state = lock(&self.state);
        if state.is_playing != is_playing {
            state.is_playing = is_playing;
            if state.is_open {
                self.page.send(Request::Play(self.id, is_playing));
            }
            // The time that it was paused doesn't count.
            if let Some((_, since)) = lock(&self.page.heard).get_mut(&self.id) {
                *since = Instant::now();
            }
        }
    }

    fn clear(&self) {
        let mut state = lock(&self.state);
        state.round += 1;
        state.pushed = 0;
        if state.is_open {
            self.page.send(Request::Clear(self.id, state.round));
        }
    }

    fn set_volume(&self, volume: f32) {
        let mut state = lock(&self.state);
        if state.volume != volume {
            state.volume = volume;
            if state.is_open {
                self.page.send(Request::Volume(self.id, volume));
            }
        }
    }

    fn played(&self) -> u64 {
        self.since_report(|progress| progress.heard)
    }

    fn taken(&self) -> u64 {
        self.since_report(|progress| progress.taken)
    }

    fn missed(&self) -> u64 {
        lock(&self.page.heard)
            .get(&self.id)
            .map_or(0, |(progress, _)| progress.missed)
    }
}

impl Drop for PageSound {
    fn drop(&mut self) {
        if lock(&self.state).is_open {
            self.page.send(Request::Close(self.id));
        }
        lock(&self.page.heard).remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(mixer: &mut Mixer, process: u64, id: u32, frames: usize) {
        mixer.apply(process, Request::Samples(id, vec![0.25; 2 * frames]));
        mixer.sounds.get_mut(&(process, id)).unwrap().is_playing = true;
    }

    #[test]
    fn sounds_are_mixed_and_counted() {
        let mut mixer = Mixer::default();
        start(&mut mixer, 1, 0, 100);
        start(&mut mixer, 2, 0, 150);
        let mut output = [0.; 240];
        mixer.fill(&mut output, Duration::ZERO);
        assert_eq!(output[..2], [0.5; 2]);
        let progress = |mixer: &Mixer, process| {
            let progress = mixer.report(process)[0];
            (progress.taken, progress.heard, progress.missed)
        };
        assert_eq!(progress(&mixer, 1), (100, 100, 1));
        assert_eq!(progress(&mixer, 2), (120, 120, 0));
        // What was taken is only heard later.
        mixer.fill(&mut output, Duration::from_secs(60));
        assert_eq!(progress(&mixer, 2), (150, 0, 1));
        mixer.forget(2);
        assert!(mixer.report(2).is_empty());
    }

    #[test]
    fn a_tap_gets_the_sound_of_one_process_in_time() {
        let mut mixer = Mixer::default();
        for process in [1, 2] {
            start(&mut mixer, process, 0, 100);
        }
        let tapped = Tapped {
            process: 1,
            samples: [].into(),
            end: Instant::now(),
        };
        mixer.taps.insert(0, tapped);
        mixer.silenced = [1].into();
        mixer.fill(&mut [0.; 400], Duration::ZERO);
        let tapped = mixer.taps.get_mut(&0).unwrap();
        let (end, late) = (tapped.end, Duration::from_secs(1));
        // The other one isn't in it, and it goes on when nothing plays.
        assert_eq!(
            tapped.take(150, end),
            [vec![0.25; 100], vec![0.; 50]].concat()
        );
        assert_eq!(tapped.take(60, end), [0.; 60]);
        assert!(tapped.samples.is_empty());
        // What was heard too long ago is left out, but not what is still to come.
        let count = Tapped::SLACK + 100;
        tapped.samples = (0..count).map(|at| at as f32).collect();
        assert_eq!(tapped.take(1, end - late), [0.]);
        assert_eq!(tapped.take(10, end)[0], (count - 10) as f32);
    }

    #[test]
    fn a_silenced_page_goes_on_unheard() {
        let mut mixer = Mixer::default();
        start(&mut mixer, 1, 0, 100);
        start(&mut mixer, 2, 0, 100);
        mixer.apply(3, Request::Samples(0, vec![0.; 200]));
        mixer.sounds.get_mut(&(3, 0)).unwrap().is_playing = true;
        mixer.silenced = [1].into();
        let mut output = [0.; 20];
        mixer.fill(&mut output, Duration::ZERO);
        assert_eq!(output[..2], [0.25; 2]);
        assert_eq!(mixer.report(1)[0].taken, 10);
        assert_eq!([1, 2, 3].map(|it| mixer.is_heard(it)), [true, true, false]);
        mixer.sounds.get_mut(&(1, 0)).unwrap().is_playing = false;
        assert!(!mixer.is_heard(1));
    }

    #[test]
    fn a_page_can_only_use_its_share() {
        let mut mixer = Mixer::default();
        for id in 0..2 * MOST_SOUNDS as u32 {
            mixer.apply(1, Request::Volume(id, f32::NAN));
        }
        assert_eq!(mixer.of(1).count(), MOST_SOUNDS);
        for _ in 0..3 {
            start(&mut mixer, 1, 0, MOST_WAITING);
        }
        assert_eq!(mixer.sounds[&(1, 0)].waiting.len(), MOST_WAITING);
    }

    #[test]
    fn a_page_cannot_change_the_sound_of_others() {
        let mut mixer = Mixer::default();
        start(&mut mixer, 1, 0, 4);
        let numbers = [f32::NAN, f32::INFINITY, f32::MIN, f32::MAX];
        for id in 0..2 {
            start(&mut mixer, 2, id, 0);
            mixer.apply(2, Request::Samples(id, numbers.to_vec()));
        }
        let mut output = [0.; 4];
        mixer.fill(&mut output, Duration::ZERO);
        assert_eq!(output[..2], [0.25; 2]);
        assert!(output[2] < -0.7 && output[3] == 1., "{output:?}");
    }

    #[test]
    fn a_page_cannot_silence_others() {
        const FRAMES: usize = RATE as usize;
        let tone = |frame: usize| {
            if (frame / 50).is_multiple_of(2) {
                0.5
            } else {
                -0.5
            }
        };
        let mut mixer = Mixer::default();
        start(&mut mixer, 1, 0, 0);
        let samples = (0..2 * FRAMES).map(|index| tone(index / 2)).collect();
        mixer.apply(1, Request::Samples(0, samples));
        for id in 0..3 {
            start(&mut mixer, 2, id, 0);
            mixer.apply(2, Request::Samples(id, vec![1.; 2 * FRAMES]));
        }
        let mut output = vec![0.; 2 * FRAMES];
        mixer.fill(&mut output, Duration::ZERO);
        let last = output.iter().enumerate().skip(FRAMES);
        for (index, value) in last {
            assert!((value - tone(index / 2)).abs() < 0.1, "{index}: {value}");
        }
    }
}
