//! Runs the system's own decoders in a process of their own, one for each page process that needs
//! them. The page process asks the browser process to connect the two, and can't reach the decoder
//! process in any other way. That one is locked down like a page process, and only gets packets and
//! gives back pictures and samples.

use std::io;
use std::process::{self, Child, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use ipc_channel::TryRecvError;
use ipc_channel::ipc::{self, IpcOneShotServer, IpcReceiver, IpcSender, IpcSharedMemory};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};

use crate::demux::{Packet, Time, Track};
use crate::pictures::{self, Broken, Show};
use crate::sound::Samples;
use crate::system::{self, Colors, Frame};

/// The first argument of this program when it's started as a decoder process. The second one is
/// the name of the channel to the browser.
pub const ARGUMENT: &str = "--decoder-process";
/// For one page process.
const MOST_DECODERS: usize = 16;
/// A decoder that isn't used for this long ends, and so does a process without any. A paused video
/// gets a new one when it goes on.
const IDLE: Duration = Duration::from_secs(30);
/// How long a new process may take to connect, as for page processes.
const TIME_TO_START: Duration = Duration::from_secs(60);
/// How long a running process may take to accept a request, which it does at once.
const TIME_TO_TAKE: Duration = Duration::from_secs(10);
/// In bytes. The descriptions in real files have less than a hundred.
const LONGEST_SETUP: usize = 64 << 10;

/// Asks for a decoder. The page process keeps the other ends of the channels.
#[derive(Debug, Deserialize, Serialize)]
pub struct Open {
    track: Track,
    commands: GenericReceiver<Command>,
    answers: GenericSender<Answer>,
}

impl Open {
    /// The browser process keeps these while the decoder process starts.
    pub fn is_small(&self) -> bool {
        self.track.setup.len() <= LONGEST_SETUP
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum Command {
    Decode(Time, Vec<u8>),
    Finish,
    Reset,
}

/// There's one for each command except `Reset`, and one at the start.
#[derive(Debug, Deserialize, Serialize)]
enum Answer {
    Ready,
    /// There are too many decoders already.
    Busy,
    Pictures(Vec<SharedFrame>),
    Sound(Samples),
    Broken,
    /// The process ended before it took the request. This comes from the browser process.
    Gone,
}

/// The planes are large, so they aren't copied into the message. `GenericSharedMemory` would only
/// work between processes that Servo itself has started.
#[derive(Debug, Deserialize, Serialize)]
struct SharedFrame {
    time: Time,
    width: u32,
    height: u32,
    colors: Colors,
    is_full_range: bool,
    planes: IpcSharedMemory,
}

/// What a decoder process tells the browser process.
#[derive(Debug, Deserialize, Serialize)]
enum Note {
    /// It took a request.
    Taken,
    /// It ends, because it has nothing to do.
    Idle,
}

/// What a new decoder process sends to the browser process: where it takes requests, and where its
/// notes come from.
type Connection = (IpcSender<IpcReceiver<Open>>, IpcReceiver<Note>);

/// How a decoder process ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    /// It had nothing to do.
    Idle,
    /// Or it doesn't answer.
    Crash,
}

/// The decoder process of one page process, seen from the browser process.
pub struct DecoderProcess {
    /// On Windows this is a launcher, which ends as soon as it has started the real process.
    process: Child,
    requests: IpcSender<Open>,
    /// Closes when the process ends, on every system.
    notes: IpcReceiver<Note>,
    /// When it was started or got its last request.
    asked: Instant,
}

impl DecoderProcess {
    /// On Linux, this can take as long as a download. The error is `NotFound` if that fails.
    pub fn start() -> io::Result<Self> {
        let other = |error: ipc_channel::IpcError| io::Error::other(error.to_string());
        let (server, token) = IpcOneShotServer::<Connection>::new()?;
        let (requests, for_process) = ipc::channel()?;
        let mut command = process::Command::new(std::env::current_exe()?);
        command
            .args([ARGUMENT, &token])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // The process can only take what it already has into its sandbox.
        #[cfg(target_os = "linux")]
        command.stdin(library()?);
        let mut process = command.stderr(Stdio::null()).spawn()?;
        let end = Instant::now() + TIME_TO_START;
        let has_failed = |process: &mut Child| {
            let end = process.try_wait().ok().flatten();
            end.is_some_and(|status| !cfg!(windows) || !status.success())
        };
        let connection = server
            .accept_from(process.id(), || {
                !has_failed(&mut process) && Instant::now() < end
            })
            .and_then(|(_, (connect, notes))| connect.send(for_process).map(|()| notes));
        match connection {
            Ok(notes) => Ok(Self {
                process,
                requests,
                notes,
                asked: Instant::now(),
            }),
            Err(error) => {
                stop(&mut process);
                Err(other(error))
            }
        }
    }

    /// Returns how the process has ended, if it didn't take the request any more. The page process
    /// hears of that here, because on Windows, the channels in a request that nobody takes stay
    /// open.
    pub fn open(&mut self, request: Open) -> Option<End> {
        let answers = request.answers.clone();
        let asked = Instant::now();
        let _ = self.requests.send(request);
        let end = match self.notes.try_recv_timeout(TIME_TO_TAKE) {
            Ok(Note::Taken) => {
                self.asked = asked;
                return None;
            }
            Ok(Note::Idle) => self.idle(),
            Err(_) => End::Crash,
        };
        let _ = answers.send(Answer::Gone);
        Some(end)
    }

    /// `None` while it runs.
    pub fn end(&self) -> Option<End> {
        match self.notes.try_recv() {
            Err(TryRecvError::Empty) | Ok(Note::Taken) => None,
            Ok(Note::Idle) => Some(self.idle()),
            Err(_) => Some(End::Crash),
        }
    }

    /// The process may be hacked, and it could be started again without end if this was just
    /// believed.
    fn idle(&self) -> End {
        if self.asked.elapsed() < IDLE {
            End::Crash
        } else {
            End::Idle
        }
    }
}

#[cfg(target_os = "linux")]
fn library() -> io::Result<std::fs::File> {
    crate::openh264::library().map_err(|error| io::Error::new(io::ErrorKind::NotFound, error))
}

impl Drop for DecoderProcess {
    fn drop(&mut self) {
        stop(&mut self.process);
    }
}

fn stop(process: &mut Child) {
    let _ = process.kill();
    #[cfg(windows)]
    ipc_channel::broker::end_process(process.id());
    let _ = process.wait();
}

/// Everything that a decoder process does. It has to be locked down already.
pub fn run(token: String) -> Result<(), Box<dyn std::error::Error>> {
    let (sender, requests) = ipc::channel()?;
    let (notes, for_browser) = ipc::channel()?;
    IpcSender::connect(token)?.send((sender, for_browser))?;
    let requests: IpcReceiver<Open> = requests.recv().map_err(|error| error.to_string())?;
    let mut threads: Vec<thread::JoinHandle<()>> = vec![];
    loop {
        let request = requests.try_recv_timeout(IDLE);
        threads.retain(|thread| !thread.is_finished());
        if request.is_ok() {
            notes.send(Note::Taken)?;
        }
        match request {
            Ok(request) if threads.len() < MOST_DECODERS => {
                threads.push(thread::spawn(move || serve(&request)));
            }
            Ok(request) => {
                let _ = request.answers.send(Answer::Busy);
            }
            Err(TryRecvError::Empty) if threads.is_empty() => {
                notes.send(Note::Idle)?;
                return Ok(());
            }
            Err(TryRecvError::Empty) => {}
            Err(_) => return Ok(()),
        }
    }
}

fn serve(request: &Open) {
    let Some(mut decoder) = system::open(&request.track) else {
        let _ = request.answers.send(Answer::Broken);
        return;
    };
    let mut answer = Answer::Ready;
    loop {
        if request.answers.send(answer).is_err() {
            return;
        }
        answer = loop {
            let Ok(command) = request.commands.try_recv_timeout(IDLE) else {
                return;
            };
            break match (command, &mut decoder) {
                (Command::Decode(time, data), system::Decoder::Pictures(decoder)) => {
                    decoder.decode(&data, time).map_or(Answer::Broken, share)
                }
                (Command::Decode(_, data), system::Decoder::Sound(decoder)) => {
                    decoder.decode(&data).map_or(Answer::Broken, Answer::Sound)
                }
                (Command::Finish, system::Decoder::Pictures(decoder)) => share(decoder.finish()),
                (Command::Finish, system::Decoder::Sound(_)) => Answer::Broken,
                (Command::Reset, system::Decoder::Pictures(decoder)) => {
                    decoder.reset();
                    continue;
                }
                (Command::Reset, system::Decoder::Sound(decoder)) => {
                    decoder.reset();
                    continue;
                }
            };
        };
    }
}

fn share(frames: Vec<Frame>) -> Answer {
    let share = |frame: Frame| SharedFrame {
        time: frame.time,
        width: frame.width,
        height: frame.height,
        colors: frame.colors,
        is_full_range: frame.is_full_range,
        planes: IpcSharedMemory::from_bytes(&frame.planes),
    };
    Answer::Pictures(frames.into_iter().map(share).collect())
}

/// The channels to a decoder in the decoder process.
struct Link {
    commands: GenericSender<Command>,
    answers: GenericReceiver<Answer>,
    last_used: Instant,
}

impl Link {
    /// `None` if the decoder is gone.
    fn ask(&mut self, command: Command) -> Option<Answer> {
        self.commands.send(command).ok()?;
        let answer = self.answers.recv().ok()?;
        self.last_used = Instant::now();
        Some(answer)
    }
}

type SharedLink = Arc<Mutex<Option<Link>>>;

/// Those of this page process.
static LINKS: Mutex<Vec<Weak<Mutex<Option<Link>>>>> = Mutex::new(vec![]);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why there's no decoder.
#[derive(Clone, Copy, PartialEq)]
enum Missing {
    /// All of them are in use.
    Busy,
    /// The system can't decode this.
    Unsupported,
    /// The process can't be started, or crashed too often.
    Gone,
}

/// A decoder that wasn't used for this long can be taken by others.
const RESTS: Duration = Duration::from_secs(1);
/// How long to wait for one that others use.
const PATIENCE: Duration = Duration::from_secs(2);
/// The browser process may only notice after a moment that the decoder process has ended.
const TRIES: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(50),
    Duration::from_millis(500),
];

/// The caller holds the lock of the link that it wants to connect, so that one counts as used.
fn make_room() -> bool {
    let links: Vec<SharedLink> = {
        let mut links = lock(&LINKS);
        links.retain(|link| link.strong_count() > 0);
        links.iter().filter_map(Weak::upgrade).collect()
    };
    let mut used = 0;
    let mut idlest: Option<(Instant, MutexGuard<Option<Link>>)> = None;
    for link in &links {
        let Ok(link) = link.try_lock() else {
            used += 1;
            continue;
        };
        let Some(last_used) = link.as_ref().map(|link| link.last_used) else {
            continue;
        };
        used += 1;
        if last_used.elapsed() >= RESTS
            && idlest.as_ref().is_none_or(|(other, _)| last_used < *other)
        {
            idlest = Some((last_used, link));
        }
    }
    if used > MOST_DECODERS {
        let Some((_, mut link)) = idlest else {
            return false;
        };
        *link = None;
    }
    true
}

fn connect(track: &Track) -> Result<Link, Missing> {
    let mut missing = Missing::Gone;
    for pause in TRIES {
        thread::sleep(pause);
        let start = Instant::now();
        while !make_room() {
            if start.elapsed() >= PATIENCE {
                return Err(Missing::Busy);
            }
            thread::sleep(Duration::from_millis(50));
        }
        let (commands, for_process) = generic_channel::channel().ok_or(Missing::Gone)?;
        let (for_page, answers) = generic_channel::channel().ok_or(Missing::Gone)?;
        let request = Open {
            track: track.clone(),
            commands: for_process,
            answers: for_page,
        };
        crate::sounds::open_decoder(request).ok_or(Missing::Gone)?;
        missing = match answers.recv() {
            Ok(Answer::Ready) => {
                return Ok(Link {
                    commands,
                    answers,
                    last_used: Instant::now(),
                });
            }
            Ok(Answer::Busy) => Missing::Busy,
            Ok(Answer::Gone) | Err(_) => Missing::Gone,
            Ok(_) => return Err(Missing::Unsupported),
        };
    }
    Err(missing)
}

/// The packets since the last key picture, for a new decoder. In bytes.
const MOST_KEPT: usize = 32 << 20;

/// A decoder in the decoder process, seen from the page process. When it isn't used, it can lose the
/// real one, and gets another one later.
pub struct Remote {
    track: Track,
    link: SharedLink,
    /// What a new decoder needs to go on in the middle.
    kept: Vec<Command>,
    kept_size: usize,
    /// If something is missing there, only the next key picture can be decoded by a new one.
    is_complete: bool,
    /// The time of the last picture that came out.
    shown: Time,
    /// A new decoder starts further back, and all pictures up to this time have come out before.
    came_out: Time,
    is_gone: bool,
}

impl Remote {
    /// `None` if the system has no decoder for this.
    pub fn open(track: &Track) -> Option<Self> {
        let link = SharedLink::default();
        lock(&LINKS).push(Arc::downgrade(&link));
        {
            let mut link = lock(&link);
            match connect(track) {
                Ok(new) => *link = Some(new),
                Err(Missing::Busy) => {}
                Err(_) => return None,
            }
        }
        let track = track.clone();
        Some(Self {
            track,
            link,
            kept: vec![],
            kept_size: 0,
            is_complete: true,
            shown: Time::MIN,
            came_out: Time::MIN,
            is_gone: false,
        })
    }

    /// Each packet of a sound stands alone, so a new decoder can go on anywhere.
    pub fn decode_sound(&self, data: &[u8]) -> Option<Samples> {
        let mut link = lock(&self.link);
        for _ in 0..2 {
            if link.is_none() {
                *link = connect(&self.track).ok();
            }
            match link.as_mut()?.ask(Command::Decode(0, data.to_vec())) {
                Some(Answer::Sound(samples)) if samples.is_valid() => return Some(samples),
                Some(_) => return None,
                None => *link = None,
            }
        }
        None
    }

    pub fn reset(&self) {
        let mut link = lock(&self.link);
        if link
            .as_ref()
            .is_some_and(|link| link.commands.send(Command::Reset).is_err())
        {
            *link = None;
        }
    }

    fn forget(&mut self) {
        self.kept.clear();
        self.kept_size = 0;
    }

    /// Has the last of the packets that were kept decoded, and then the command, if there's one.
    fn work(&mut self, then: Option<Command>, show: &mut dyn Show) -> Result<(), Broken> {
        let shared = self.link.clone();
        let mut link = lock(&shared);
        let last = then
            .clone()
            .or_else(|| self.kept.last().cloned())
            .ok_or(Broken)?;
        if let Some(open) = &mut *link
            && let Some(answer) = open.ask(last)
        {
            return self.show(answer, show);
        }
        // It wasn't used for a while, or its process has ended.
        *link = None;
        if !self.is_complete || self.kept.is_empty() {
            return Ok(());
        }
        let mut new = match connect(&self.track) {
            Ok(new) => new,
            // It's tried again with the next packet.
            Err(Missing::Busy) => return Ok(()),
            Err(_) => {
                self.is_gone = true;
                return Err(Broken);
            }
        };
        self.came_out = self.shown;
        let mut result = Ok(());
        for command in std::mem::take(&mut self.kept) {
            let answer = new.ask(command.clone());
            self.kept.push(command);
            let Some(answer) = answer else {
                // Something in there makes it crash, so it doesn't get that again.
                self.forget();
                self.is_complete = false;
                return Err(Broken);
            };
            result = self.show(answer, show);
        }
        if let Some(command) = then
            && let Some(answer) = new.ask(command)
        {
            result = self.show(answer, show);
        }
        *link = Some(new);
        result
    }

    /// Leaves out what was shown before.
    fn show(&mut self, answer: Answer, show: &mut dyn Show) -> Result<(), Broken> {
        let Answer::Pictures(frames) = answer else {
            return Err(Broken);
        };
        for frame in frames {
            if frame.time <= self.came_out {
                continue;
            }
            // They come out in their order, so the others are new.
            self.came_out = Time::MIN;
            self.shown = frame.time;
            if show.wants(frame.time) {
                let (width, height) = (frame.width, frame.height);
                let picture = pictures::draw_quarter(
                    frame.time,
                    (width, height),
                    &frame.planes,
                    frame.colors,
                    frame.is_full_range,
                );
                show.show(picture.ok_or(Broken)?);
            }
        }
        Ok(())
    }
}

impl pictures::Decoder for Remote {
    fn decode(&mut self, packet: &Packet, show: &mut dyn Show) -> Result<(), Broken> {
        if self.kept_size + packet.data.len() > MOST_KEPT {
            self.forget();
            self.is_complete = false;
        }
        if packet.is_key && !self.is_complete {
            self.forget();
            self.is_complete = true;
        }
        self.kept_size += packet.data.len();
        self.kept
            .push(Command::Decode(packet.time, packet.data.clone()));
        let result = self.work(None, show);
        // Only now, because some pictures before this one may have come out just now.
        if packet.is_key {
            self.kept.drain(..self.kept.len().saturating_sub(1));
            self.kept_size = packet.data.len();
        }
        result
    }

    fn finish(&mut self, show: &mut dyn Show) {
        let _ = self.work(Some(Command::Finish), show);
    }

    fn reset(&mut self) {
        self.forget();
        self.is_complete = true;
        self.shown = Time::MIN;
        self.came_out = Time::MIN;
        Remote::reset(self);
    }

    fn is_gone(&self) -> bool {
        self.is_gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::Codec;
    use crate::pictures::Picture;
    use crate::system::Colors;

    struct Times(Vec<Time>);

    impl Show for Times {
        fn wants(&mut self, time: Time) -> bool {
            self.0.push(time);
            false
        }

        fn show(&mut self, _: Picture) {}
    }

    /// A new decoder may give them out later than the one before did.
    #[test]
    fn a_new_decoder_repeats_no_pictures() {
        let mut remote = Remote {
            track: Track {
                id: 1,
                codec: Codec::H264,
                setup: vec![],
                width: 2,
                height: 2,
                rate: 0,
                channels: 0,
            },
            link: SharedLink::default(),
            kept: vec![],
            kept_size: 0,
            is_complete: true,
            shown: 3,
            came_out: 3,
            is_gone: false,
        };
        let mut seen = Times(vec![]);
        for times in [&[1, 2][..], &[], &[3, 4], &[5]] {
            let frame = |&time: &Time| SharedFrame {
                time,
                width: 2,
                height: 2,
                planes: IpcSharedMemory::from_bytes(&[]),
                colors: Colors::Unknown,
                is_full_range: false,
            };
            let answer = Answer::Pictures(times.iter().map(frame).collect());
            assert!(remote.show(answer, &mut seen).is_ok());
        }
        assert_eq!(seen.0, [4, 5]);
    }

    #[test]
    fn a_process_cannot_be_idle_at_once() {
        let (requests, _for_process) = ipc::channel().unwrap();
        let (for_browser, notes) = ipc::channel().unwrap();
        let mut program = process::Command::new(std::env::current_exe().unwrap());
        let mut process = DecoderProcess {
            process: program.arg("--list").stdout(Stdio::null()).spawn().unwrap(),
            requests,
            notes,
            asked: Instant::now(),
        };
        assert_eq!(process.end(), None);
        for_browser.send(Note::Idle).unwrap();
        assert_eq!(process.end(), Some(End::Crash));
        if let Some(before) = Instant::now().checked_sub(IDLE) {
            process.asked = before;
            for_browser.send(Note::Idle).unwrap();
            assert_eq!(process.end(), Some(End::Idle));
        }
    }
}
