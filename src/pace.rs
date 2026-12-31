//! Tells Servo when to begin the next picture of a page on which something moves, so that there is
//! one for each that the display shows. By itself, Servo begins 125 a second on every display.

use std::cell::{Cell, RefCell, RefMut};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use servo::RefreshDriver;
use winit::window::Window;

// The vault's window follows the display in the same way, but also waits for other things.
#[allow(dead_code)]
#[path = "../vault/src/window/beat.rs"]
mod beat;

use beat::Beat;

/// For so long, pictures begin at the right time even if the window's thread is busy. Pages could
/// tell from late ones what it's doing, for example how many letters somebody types into the bar.
const AHEAD: Duration = Duration::from_millis(100);

/// This tells the pages, and wakes up the window's event loop, where Servo then goes on.
type Begin = Box<dyn Fn() + Send>;

pub struct Pace {
    window: Rc<Window>,
    beat: RefCell<Beat>,
    timer: Timer,
    /// The last picture that the timer knows of.
    last: Cell<Instant>,
    is_due: Arc<AtomicBool>,
}

impl Pace {
    pub fn of(window: Rc<Window>) -> Self {
        Self {
            beat: RefCell::new(Beat::of(&window)),
            window,
            timer: Timer::new(),
            last: Cell::new(Instant::now()),
            is_due: Arc::default(),
        }
    }

    /// Whether the next picture is due. Servo only asks for further ones when the window is drawn, so
    /// it has to be drawn even if nothing has changed.
    pub fn is_due(&self) -> bool {
        self.is_due.swap(false, Ordering::Relaxed)
    }

    /// Does this when the next picture begins, unless the window's thread hears of that anyway.
    pub fn observe(&self, begin: Begin) {
        let now = Instant::now();
        let at = self.beat(now).next(now);
        if at > self.last.get() {
            self.add(at, begin);
        }
    }

    fn add(&self, at: Instant, begin: Begin) {
        let is_due = self.is_due.clone();
        let begin = move || {
            is_due.store(true, Ordering::Relaxed);
            begin();
        };
        self.timer.add(at, Box::new(begin));
    }

    fn beat(&self, now: Instant) -> RefMut<'_, Beat> {
        let mut beat = self.beat.borrow_mut();
        beat.follow(&self.window, now);
        beat
    }
}

impl RefreshDriver for Pace {
    /// Servo asks for this at the start of each picture, if something still moves.
    fn observe_next_frame(&self, begin: Begin) {
        let now = Instant::now();
        let beat = self.beat(now);
        let begin = Arc::new(Mutex::new(begin));
        while self.last.get() < now + AHEAD {
            // The same picture can begin a little later when this asks again.
            let at = beat.next(now.max(self.last.get() + Duration::from_millis(1)));
            self.last.set(at);
            let begin = begin.clone();
            self.add(at, Box::new(move || begin.lock().unwrap()()));
        }
    }
}

/// A thread that waits. The event loop can't do that itself: it stands still on Windows while
/// somebody drags the window.
#[derive(Clone)]
pub struct Timer(Sender<(Instant, Begin)>);

impl Timer {
    pub fn new() -> Self {
        let (timer, waiting) = channel::<(Instant, Begin)>();
        thread::spawn(move || {
            for (at, begin) in waiting {
                // More exact on Windows than waiting for a message with a time limit.
                thread::sleep(at.saturating_duration_since(Instant::now()));
                begin();
            }
        });
        Self(timer)
    }

    pub fn add(&self, at: Instant, begin: Begin) {
        // The thread only ends after this.
        let _ = self.0.send((at, begin));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn begins_in_time() {
        let timer = Timer::new();
        let (sender, begun) = channel();
        let soon = Instant::now() + Duration::from_millis(30);
        // Two things may wait for the same one.
        for name in ["one", "other"] {
            let sender = sender.clone();
            timer.add(soon, Box::new(move || sender.send(name).unwrap()));
        }
        assert_eq!((begun.recv(), begun.recv()), (Ok("one"), Ok("other")));
        assert!(Instant::now() >= soon);
    }
}
