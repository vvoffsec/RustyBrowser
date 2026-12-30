//! Tells Servo when to begin the next picture of a page on which something moves, so that there is
//! one for each that the display shows. By itself, Servo begins 125 a second on every display.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Instant;

use servo::RefreshDriver;
use winit::event::WindowEvent;
use winit::window::Window;

// The vault's window follows the display in the same way, but also waits for other things.
#[allow(dead_code)]
#[path = "../vault/src/window/beat.rs"]
mod beat;

use beat::Beat;

/// This wakes up the window's event loop, where Servo then goes on.
type Begin = Box<dyn Fn() + Send>;

pub struct Pace {
    window: Rc<Window>,
    beat: RefCell<Beat>,
    queue: Queue,
}

impl Pace {
    pub fn of(window: Rc<Window>) -> Self {
        Self {
            beat: RefCell::new(Beat::of(&window)),
            window,
            queue: Queue::new(),
        }
    }

    /// Nothing moves while nobody can see it, as far as the system says so.
    pub fn hear(&self, event: &WindowEvent) {
        if let Some(is_hidden) = hides(event) {
            self.queue.hide(is_hidden);
        }
    }
}

impl RefreshDriver for Pace {
    /// Servo asks for this at the start of each picture, if something still moves.
    fn observe_next_frame(&self, begin: Begin) {
        let now = Instant::now();
        let mut beat = self.beat.borrow_mut();
        beat.follow(&self.window, now);
        self.queue.add(beat.next(now), begin);
    }
}

fn hides(event: &WindowEvent) -> Option<bool> {
    match event {
        WindowEvent::Occluded(is_hidden) => Some(*is_hidden),
        // Windows doesn't say that, and only makes a minimized window this small.
        WindowEvent::Resized(size) if cfg!(windows) => Some(size.width == 0 || size.height == 0),
        _ => None,
    }
}

struct Queue {
    /// To a thread that waits. The event loop can't do that itself: it stands still on Windows while
    /// somebody drags the window.
    timer: Sender<(Instant, Begin)>,
    is_hidden: Cell<bool>,
    /// What waits until the window can be seen again.
    held: RefCell<Vec<(Instant, Begin)>>,
}

impl Queue {
    fn new() -> Self {
        let (timer, waiting) = channel::<(Instant, Begin)>();
        thread::spawn(move || {
            for (at, begin) in waiting {
                // More exact on Windows than waiting for a message with a time limit.
                thread::sleep(at.saturating_duration_since(Instant::now()));
                begin();
            }
        });
        Self {
            timer,
            is_hidden: Cell::new(false),
            held: RefCell::default(),
        }
    }

    fn add(&self, at: Instant, begin: Begin) {
        if self.is_hidden.get() {
            self.held.borrow_mut().push((at, begin));
        } else {
            // The thread only ends after this queue.
            let _ = self.timer.send((at, begin));
        }
    }

    fn hide(&self, is_hidden: bool) {
        self.is_hidden.set(is_hidden);
        if !is_hidden {
            for (at, begin) in self.held.take() {
                self.add(at, begin);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use winit::dpi::PhysicalSize;

    use super::*;

    #[test]
    fn begins_in_time_and_only_while_somebody_can_see_it() {
        let queue = Queue::new();
        let (sender, begun) = channel();
        let add = |name: &'static str, at: Instant| {
            let sender = sender.clone();
            queue.add(at, Box::new(move || sender.send(name).unwrap()));
        };
        let soon = Instant::now() + Duration::from_millis(30);
        // Two things may wait for the same one.
        add("one", soon);
        add("other", soon);
        assert_eq!((begun.recv(), begun.recv()), (Ok("one"), Ok("other")));
        assert!(Instant::now() >= soon);

        queue.hide(true);
        add("hidden", Instant::now());
        assert!(begun.recv_timeout(Duration::from_millis(50)).is_err());
        queue.hide(true);
        queue.hide(false);
        assert_eq!(begun.recv(), Ok("hidden"));
        queue.hide(false);
        add("shown", Instant::now());
        assert_eq!(begun.recv(), Ok("shown"));
        assert!(begun.try_recv().is_err());
    }

    #[test]
    fn a_covered_window_stays_hidden_when_its_size_changes() {
        let resized =
            |width, height| hides(&WindowEvent::Resized(PhysicalSize::new(width, height)));
        assert_eq!(hides(&WindowEvent::Occluded(true)), Some(true));
        assert_eq!(hides(&WindowEvent::Occluded(false)), Some(false));
        let on_windows = |is_hidden| cfg!(windows).then_some(is_hidden);
        assert_eq!(resized(800, 600), on_windows(false));
        assert_eq!(resized(0, 0), on_windows(true));
        assert_eq!(hides(&WindowEvent::Focused(false)), None);
    }
}
