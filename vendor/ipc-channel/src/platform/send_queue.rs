//! Keeps this process from waiting for others that don't read their messages.
//!
//! Once [`turn_on`] was called, a message for which a channel has no space goes into a queue, and
//! a thread sends it later. Everything that is sent on the same channel after it has to wait in
//! the same queue, so the order stays the same. A process that never reads would fill up this one,
//! so a channel with too much waiting is given up: its messages are dropped, and sending fails.
//!
//! Channels whose receiver is in this same process still make the sender wait, which keeps fast
//! senders from running ahead.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::os::{OsError, OsIpcSender, OutgoingMessage};

/// How much may wait to be sent on one channel, in bytes. After that, the channel is given up.
const MAX_WAITING: usize = 128 * 1024 * 1024;

/// How much may wait on all channels together. After that, the one with the most is given up.
const MAX_WAITING_IN_TOTAL: usize = 512 * 1024 * 1024;

/// What a channel or shared memory in a waiting message counts for, because there can only be a
/// limited number of them.
pub(super) const WEIGHT_OF_CHANNEL: usize = 64 * 1024;

/// What every waiting message counts for.
const WEIGHT_OF_MESSAGE: usize = 512;

/// How often to try again: soon at first, then less and less while nothing changes.
const SHORTEST_PAUSE: Duration = Duration::from_millis(1);
const LONGEST_PAUSE: Duration = Duration::from_millis(100);

/// How many messages of one channel are sent before it is the turn of the others.
const MESSAGES_PER_TURN: usize = 64;

pub(super) enum TrySendError<M, E> {
    /// There is no space. This is the message.
    Full(M),
    Failed(E),
}

static IS_ON: AtomicBool = AtomicBool::new(false);

/// Whether there is any queue, to find out without a lock.
static HAS_QUEUES: AtomicBool = AtomicBool::new(false);

static QUEUES: Mutex<Option<Queues>> = Mutex::new(None);

/// Wakes the thread up.
static NEW_QUEUE: Condvar = Condvar::new();

thread_local! {
    static LAST_QUEUE: RefCell<Waiting> = RefCell::default();
    static IS_FOR_ANOTHER_PROCESS: Cell<bool> = const { Cell::new(false) };
}

/// How many bytes wait for the receiver of one channel. It changes while they are sent.
#[derive(Clone, Default)]
pub struct Waiting(Arc<AtomicUsize>);

impl Waiting {
    pub fn bytes(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

fn remember(last: Waiting) {
    // A thread that is ending can still send something, but not ask about it.
    let _ = LAST_QUEUE.try_with(|queue| queue.replace(last));
}

/// What waits on the channel on which this thread sent its last message.
pub fn waiting_after_last_send() -> Waiting {
    LAST_QUEUE.with_borrow(Waiting::clone)
}

pub fn for_another_process<T>(create: impl FnOnce() -> T) -> T {
    IS_FOR_ANOTHER_PROCESS.set(true);
    let result = create();
    IS_FOR_ANOTHER_PROCESS.set(false);
    result
}

/// Whether the receiver of a channel that this thread creates now stays in this process.
pub(super) fn new_receiver_stays_here() -> bool {
    !IS_FOR_ANOTHER_PROCESS.get()
}

#[derive(Default)]
struct Queues {
    by_channel: HashMap<u64, Queue>,
    waiting: usize,
    has_thread: bool,
}

struct Queue {
    /// Keeps the channel open until everything is sent.
    sender: OsIpcSender,
    messages: VecDeque<(OutgoingMessage<'static>, usize)>,
    waiting: Waiting,
    /// The size of the largest message so far.
    largest: usize,
    given_up: bool,
    next_try: Instant,
    pause: Duration,
}

pub fn turn_on() {
    IS_ON.store(true, Ordering::Relaxed);
}

pub(super) fn send(sender: &OsIpcSender, message: OutgoingMessage) -> Result<(), OsError> {
    if !IS_ON.load(Ordering::Relaxed) {
        return sender.send_and_wait(message);
    }
    remember(Waiting::default());
    if HAS_QUEUES.load(Ordering::SeqCst) && !sender.receiver_is_here() {
        let channel = sender.channel_id()?;
        let mut queues = lock();
        let queues = queues.get_or_insert_default();
        if queues.by_channel.contains_key(&channel) {
            return queues.add(channel, sender, message.into_owned());
        }
    }
    match sender.try_send(message) {
        Ok(()) => Ok(()),
        Err(TrySendError::Failed(error)) => Err(error),
        Err(TrySendError::Full(message)) if sender.receiver_is_here() => {
            sender.send_and_wait(message)
        },
        Err(TrySendError::Full(message)) => {
            let channel = sender.channel_id()?;
            let message = message.into_owned();
            lock().get_or_insert_default().add(channel, sender, message)
        },
    }
}

fn lock() -> MutexGuard<'static, Option<Queues>> {
    QUEUES.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Queues {
    fn add(
        &mut self,
        channel: u64,
        sender: &OsIpcSender,
        message: OutgoingMessage<'static>,
    ) -> Result<(), OsError> {
        if !self.has_thread {
            thread::Builder::new()
                .name("IpcSendQueue".into())
                .spawn(run)
                .map_err(|_| OsError::given_up())?;
            self.has_thread = true;
        }

        let weight = message.weight() + WEIGHT_OF_MESSAGE;
        let queue = self.by_channel.entry(channel).or_insert_with(|| {
            NEW_QUEUE.notify_one();
            Queue {
                sender: sender.clone(),
                messages: VecDeque::new(),
                waiting: Waiting::default(),
                largest: 0,
                given_up: false,
                next_try: Instant::now() + SHORTEST_PAUSE,
                pause: SHORTEST_PAUSE,
            }
        });
        HAS_QUEUES.store(true, Ordering::SeqCst);
        // A single message may be larger than the limit, and others may follow it.
        if queue.waiting.bytes().saturating_sub(queue.largest) > MAX_WAITING {
            self.waiting -= queue.give_up();
        }
        if queue.given_up {
            return Err(OsError::given_up());
        }
        queue.messages.push_back((message, weight));
        queue.largest = queue.largest.max(weight);
        queue.waiting.0.fetch_add(weight, Ordering::Relaxed);
        remember(queue.waiting.clone());
        self.waiting += weight;

        // With many channels, the one with the most has to go.
        if self.waiting > MAX_WAITING_IN_TOTAL && self.by_channel.len() > 1 {
            let largest = self
                .by_channel
                .values_mut()
                .max_by_key(|queue| queue.waiting.bytes());
            self.waiting -= largest.map_or(0, Queue::give_up);
        }
        Ok(())
    }
}

impl Queue {
    /// Returns how much was waiting. The queue stays as long as the receiver, so that nothing
    /// more is sent after the gap.
    fn give_up(&mut self) -> usize {
        self.given_up = true;
        self.messages.clear();
        self.waiting.0.swap(0, Ordering::Relaxed)
    }

    fn sent(&self, weight: usize) {
        self.waiting.0.fetch_sub(weight, Ordering::Relaxed);
    }

    /// Sends what there is space for. Returns whether this queue has done its job.
    fn try_sending(&mut self) -> bool {
        if self.given_up {
            self.next_try = Instant::now() + Duration::from_secs(1);
            return self.sender.receiver_is_gone();
        }
        for turn in 0..MESSAGES_PER_TURN {
            let Some((message, weight)) = self.messages.pop_front() else {
                return true;
            };
            match self.sender.try_send(message) {
                Ok(()) => self.sent(weight),
                Err(TrySendError::Full(message)) => {
                    self.messages.push_front((message, weight));
                    self.pause = if turn > 0 {
                        SHORTEST_PAUSE
                    } else {
                        LONGEST_PAUSE.min(self.pause * 2)
                    };
                    self.next_try = Instant::now() + self.pause;
                    return false;
                },
                // The receiver is gone, or can't get this message.
                Err(TrySendError::Failed(_)) => {
                    self.sent(weight);
                    if self.sender.receiver_is_gone() {
                        return true;
                    }
                },
            }
        }
        false
    }
}

/// The thread that empties the queues. It ends when there are none left.
fn run() {
    let mut guard = lock();
    loop {
        let queues = guard.get_or_insert_default();
        let now = Instant::now();
        let mut next_try = now + LONGEST_PAUSE;
        let mut sent = 0;
        queues.by_channel.retain(|_, queue| {
            if queue.next_try <= now {
                let before = queue.waiting.bytes();
                let is_done = queue.try_sending();
                if is_done {
                    queue.give_up();
                    sent += before;
                    return false;
                }
                sent += before - queue.waiting.bytes();
            }
            next_try = next_try.min(queue.next_try);
            true
        });
        queues.waiting -= sent;
        if queues.by_channel.is_empty() {
            HAS_QUEUES.store(false, Ordering::SeqCst);
            queues.has_thread = false;
            return;
        }
        // Others can add messages meanwhile.
        let pause = next_try.saturating_duration_since(Instant::now());
        guard = NEW_QUEUE
            .wait_timeout(guard, pause)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}
