//! The bytes of a file while it's being loaded.
//!
//! The page's code requests the file and hands over what arrives. If the player needs another part,
//! such as after a jump, it asks the page's code to load from there, if the server can do that.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_media::player::SeekLockMsg;

use crate::demux::{Input, Step, Stop};

/// If a file can be loaded from any place, the request is stopped when this much waits.
const ENOUGH: u64 = 24 << 20;
/// A new request takes about as long as loading this much.
const NEAR: u64 = 1 << 20;
/// How much is kept of a file that can be loaded again.
const MOST_KEPT: usize = 64 << 20;
/// Other files are kept whole up to this size. Of longer ones, what was played is let go.
const MOST_KEPT_WHOLE: usize = 512 << 20;
/// How much is let go at once then.
const LET_GO: usize = 32 << 20;
/// Without anything new in between.
const MOST_TRIES: usize = 5;

/// What the page's code has to do.
pub enum Need {
    /// Stop the request, because there's enough for now.
    Pause,
    /// Load from here. The channel says when that request replaced the one before.
    From(u64, GenericSender<SeekLockMsg>),
    /// Go on handing over data.
    Data,
}

type Ask = Box<dyn Fn(Need) + Send + Sync>;

#[derive(Default)]
struct State {
    chunks: BTreeMap<u64, Chunk>,
    kept: usize,
    /// Counts up, to find the chunk that wasn't used for the longest time.
    uses: u64,
    /// Where the data that arrives next belongs.
    arriving_at: u64,
    is_arriving: bool,
    size: Option<u64>,
    can_jump: bool,
    /// Something was let go that can't be loaded again.
    has_let_go: bool,
    /// Where the player reads.
    reading_at: u64,
    is_interrupted: bool,
    is_closed: bool,
    failure: Option<&'static str>,
    tries: usize,
}

struct Chunk {
    data: Vec<u8>,
    used: u64,
    /// Whether it was read up to its end.
    was_read: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    ask: Ask,
}

#[derive(Clone)]
pub struct Loading {
    shared: Arc<Shared>,
}

impl State {
    fn chunk_at(&self, position: u64) -> Option<(u64, &Chunk)> {
        let (&start, chunk) = self.chunks.range(..=position).next_back()?;
        (position - start < chunk.data.len() as u64).then_some((start, chunk))
    }

    /// Where the part that starts at this place ends. Doesn't look for more than is wanted.
    fn end_of_part(&self, mut position: u64, wanted: u64) -> u64 {
        while position < wanted
            && let Some((start, chunk)) = self.chunk_at(position)
        {
            position = start + chunk.data.len() as u64;
        }
        position
    }

    fn insert(&mut self, mut data: Vec<u8>) {
        let mut start = self.arriving_at;
        let Some(end) = start.checked_add(data.len() as u64) else {
            // A broken file can say that something is there.
            self.fail("no file is that long");
            return;
        };
        self.arriving_at = end;
        while !data.is_empty() {
            // Leave out what is there already.
            if let Some((other, chunk)) = self.chunk_at(start) {
                let known = other + chunk.data.len() as u64 - start;
                data.drain(..(known as usize).min(data.len()));
                start += known;
                continue;
            }
            let next = self
                .chunks
                .range(start..)
                .next()
                .map(|(&next, _)| next - start);
            let rest = match next {
                Some(next) if next < data.len() as u64 => data.split_off(next as usize),
                _ => vec![],
            };
            self.kept += data.len();
            self.uses += 1;
            let length = data.len() as u64;
            self.chunks.insert(
                start,
                Chunk {
                    data,
                    used: self.uses,
                    was_read: false,
                },
            );
            start += length;
            data = rest;
        }
    }

    fn make_room(&mut self) {
        while self.can_jump && self.kept > MOST_KEPT {
            let oldest = self.chunks.iter().min_by_key(|(_, chunk)| chunk.used);
            let Some((&start, _)) = oldest else { break };
            if let Some(chunk) = self.chunks.remove(&start) {
                self.kept -= chunk.data.len();
            }
        }
        if self.can_jump || self.kept <= MOST_KEPT_WHOLE {
            return;
        }
        let mut read: Vec<_> = self
            .chunks
            .iter()
            .filter(|(_, chunk)| chunk.was_read)
            .collect();
        read.sort_unstable_by_key(|(_, chunk)| chunk.used);
        let mut rest = self.kept;
        let old = read.into_iter().take_while(|(_, chunk)| {
            let is_too_much = rest > MOST_KEPT_WHOLE - LET_GO;
            rest -= chunk.data.len();
            is_too_much
        });
        let old: Vec<_> = old.map(|(&start, _)| start).collect();
        self.has_let_go |= !old.is_empty();
        for start in old {
            if let Some(chunk) = self.chunks.remove(&start) {
                self.kept -= chunk.data.len();
            }
        }
        if self.kept > MOST_KEPT_WHOLE {
            self.fail("too much of the file waits to be played");
        }
    }

    /// Nothing is kept or taken any more.
    fn fail(&mut self, message: &'static str) {
        self.failure = Some(message);
        self.is_arriving = false;
        self.chunks.clear();
        self.kept = 0;
    }

    fn copy(&mut self, start: u64, length: usize) -> Vec<u8> {
        let mut copy = Vec::with_capacity(length);
        while copy.len() < length {
            let position = start + copy.len() as u64;
            let Some((&at, _)) = self.chunks.range(..=position).next_back() else {
                break;
            };
            self.uses += 1;
            let uses = self.uses;
            let Some(chunk) = self.chunks.get_mut(&at) else {
                break;
            };
            let Some(data) = chunk.data.get((position - at) as usize..) else {
                break;
            };
            if data.is_empty() {
                break;
            }
            let used = data.len().min(length - copy.len());
            chunk.used = uses;
            chunk.was_read |= used == data.len();
            copy.extend_from_slice(&data[..used]);
        }
        copy
    }
}

impl Loading {
    pub fn new(ask: Ask) -> Self {
        let state = State {
            is_arriving: true,
            ..State::default()
        };
        let shared = Shared {
            state: Mutex::new(state),
            changed: Condvar::new(),
            ask,
        };
        Self {
            shared: Arc::new(shared),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns whether there's a use for more.
    pub fn push(&self, data: Vec<u8>) -> bool {
        let mut state = self.state();
        if state.is_closed || !state.is_arriving {
            return state.failure.is_none();
        }
        state.tries = 0;
        state.insert(data);
        state.make_room();
        let waiting = state.arriving_at.saturating_sub(state.reading_at);
        let has_failed = state.failure.is_some();
        if state.can_jump && waiting > ENOUGH && !has_failed {
            state.is_arriving = false;
            // Before anyone can see this and ask for another part. It would be stopped instead.
            (self.shared.ask)(Need::Pause);
        }
        drop(state);
        self.shared.changed.notify_all();
        !has_failed
    }

    pub fn end(&self) {
        let mut state = self.state();
        if state.is_arriving {
            state.is_arriving = false;
            if state.size.is_none() {
                state.size = Some(state.arriving_at);
            }
        }
        drop(state);
        self.shared.changed.notify_all();
    }

    pub fn set_size(&self, size: u64) {
        self.state().size = Some(size);
        self.shared.changed.notify_all();
    }

    pub fn set_can_jump(&self, can_jump: bool) {
        self.state().can_jump = can_jump;
        self.shared.changed.notify_all();
    }

    pub fn close(&self) {
        self.state().is_closed = true;
        self.shared.changed.notify_all();
    }

    /// Whoever waits for data stops, until `go_on`.
    pub fn interrupt(&self) {
        self.state().is_interrupted = true;
        self.shared.changed.notify_all();
    }

    pub fn go_on(&self) {
        self.state().is_interrupted = false;
    }

    /// How many bytes are kept in memory.
    pub fn kept(&self) -> usize {
        self.state().kept
    }

    pub fn size(&self) -> Option<u64> {
        self.state().size
    }

    /// The parts of the file that are there, as shares of its size.
    pub fn loaded(&self) -> Vec<(f64, f64)> {
        let state = self.state();
        let Some(size) = state.size.filter(|&size| size > 0) else {
            return vec![];
        };
        let mut parts = vec![];
        let mut next = state.chunks.keys().next().copied();
        while let Some(start) = next {
            let end = state.end_of_part(start, u64::MAX);
            parts.push((start as f64 / size as f64, end as f64 / size as f64));
            next = state.chunks.range(end..).next().map(|(&start, _)| start);
        }
        parts
    }

    /// Waits until this many bytes are there, or fewer if the file ends before.
    fn wait_for(&mut self, start: u64, length: usize, all: bool) -> Step<Vec<u8>> {
        let end = start.checked_add(length as u64).ok_or(Stop::TooShort)?;
        let mut state = self.state();
        loop {
            if state.is_closed || state.is_interrupted {
                return Err(Stop::Interrupted);
            }
            if let Some(message) = state.failure {
                return Err(Stop::Broken(message));
            }
            state.reading_at = start;
            let known = state.end_of_part(start, end);
            let file_end = state.size.unwrap_or(u64::MAX);
            if known >= end.min(file_end) || (!all && known > start) {
                if all && known < end {
                    return Err(Stop::TooShort);
                }
                return Ok(state.copy(start, length));
            }
            let distance = known.checked_sub(state.arriving_at);
            let is_on_its_way = state.is_arriving && distance.is_some_and(|bytes| bytes <= NEAR);
            if is_on_its_way || (state.is_arriving && state.size.is_none() && distance.is_some()) {
                state = self.wait(state);
            } else if state.can_jump {
                if state.tries >= MOST_TRIES {
                    return Err(Stop::TooShort);
                }
                state.tries += 1;
                drop(state);
                self.request(known)?;
                state = self.state();
            } else if state.is_arriving && distance.is_some() {
                state = self.wait(state);
            } else if state.has_let_go && distance.is_none() {
                return Err(Stop::LetGo);
            } else {
                return Err(Stop::TooShort);
            }
        }
    }

    fn wait<'a>(&'a self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.shared
            .changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks for the file from this place, and waits until that has replaced the last request.
    fn request(&self, position: u64) -> Step<()> {
        let (sender, receiver) = generic_channel::channel().ok_or(Stop::Interrupted)?;
        (self.shared.ask)(Need::From(position, sender));
        let (has_worked, done) = self.answer(&receiver)?;
        let mut state = self.state();
        if has_worked {
            state.arriving_at = position;
            state.is_arriving = true;
        }
        drop(state);
        // The page's code waits for this.
        let _ = done.send(());
        if !has_worked {
            return Err(Stop::TooShort);
        }
        (self.shared.ask)(Need::Data);
        Ok(())
    }

    /// The page's code answers even if the player was closed or interrupted in the meantime, and
    /// it would panic if nobody listened. If the page is gone, so is the channel.
    fn answer(&self, receiver: &GenericReceiver<SeekLockMsg>) -> Step<SeekLockMsg> {
        loop {
            match receiver.try_recv_timeout(Duration::from_secs(1)) {
                Ok(answer) => return Ok(answer),
                Err(generic_channel::TryReceiveError::Empty) if !self.state().is_closed => {}
                Err(_) => return Err(Stop::Interrupted),
            }
        }
    }
}

impl Input for Loading {
    fn read(&mut self, start: u64, length: usize) -> Step<Vec<u8>> {
        self.wait_for(start, length, true)
    }

    fn read_some(&mut self, start: u64, length: usize) -> Step<Vec<u8>> {
        self.wait_for(start, length, false)
    }

    fn can_jump(&self) -> bool {
        self.state().can_jump
    }
}
