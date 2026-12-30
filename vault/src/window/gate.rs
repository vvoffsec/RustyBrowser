//! Keeps clicks and keys away from a question that the person can't have read yet. See
//! [`crate::session::Surroundings`] for the rules.

use std::time::{Duration, Instant};

use crate::session::TIME_TO_READ;

/// What was pressed while the program stood still comes late, and nothing says when it was. But all
/// that waited comes before the next [`Gate::look`], unless that is right after the last one: a Mac
/// may then not have asked for clicks in between. So once a look has found the time over, and
/// another one comes this much later, whatever comes was pressed after the first of them.
const BETWEEN_LOOKS: Duration = Duration::from_millis(5);

/// A key or button, with its number on the keyboard or mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressed {
    Key(u32),
    Button(u32),
}

#[derive(Default)]
pub struct Gate {
    is_focused: bool,
    is_covered: bool,
    /// How often it was closed. A picture from before that shows something else.
    closed: u64,
    /// Since when what is on the screen now can be read.
    seen: Option<Instant>,
    /// The first look that found the time over.
    looked: Option<Instant>,
    is_open: bool,
    /// What counts and is still down.
    begun: Vec<Pressed>,
    /// Keys that were down before the window came to the front or were pressed too early, and still
    /// are down. Some systems send them again as if they were new.
    held: Vec<u32>,
}

impl Gate {
    /// What is shown now looks different, so the time starts again. Keys that are down go on.
    pub fn close(&mut self) {
        self.closed += 1;
        self.seen = None;
        self.start_again();
        self.begun.retain(|begun| matches!(begun, Pressed::Key(_)));
    }

    /// Something else is shown now, and what is down wasn't meant for it. If a key stays down, it
    /// only comes as a repeated one.
    pub fn end_all(&mut self) {
        self.begun.clear();
    }

    /// The window came to the front, or another one did.
    pub fn focus(&mut self, is_focused: bool) {
        self.is_focused = is_focused;
        if !is_focused {
            // Nobody says when they are released.
            self.held.clear();
        }
        self.close();
    }

    pub fn hold(&mut self, key: u32) {
        self.held.push(key);
    }

    pub fn is_held(&self, key: u32) -> bool {
        self.held.contains(&key)
    }

    pub fn let_go(&mut self, key: u32) {
        self.held.retain(|held| *held != key);
    }

    /// Another window hides this one completely, or it's minimized.
    pub fn cover(&mut self, is_covered: bool) {
        self.is_covered = is_covered;
        self.close();
    }

    /// Whether the person has the window in front of them.
    pub fn is_in_front(&self) -> bool {
        self.is_focused && !self.is_covered
    }

    pub fn is_covered(&self) -> bool {
        self.is_covered
    }

    /// The person has the window in front of them, but what has to be read isn't on the screen yet.
    /// This number is another one each time that the gate closes.
    pub fn unseen(&self) -> Option<u64> {
        (self.is_in_front() && self.seen.is_none()).then_some(self.closed)
    }

    /// What has to be read is on the screen now.
    pub fn shown(&mut self, now: Instant) {
        if self.is_in_front() && self.seen.is_none() {
            self.seen = Some(now);
        }
    }

    /// The person is still busy with something else, so the time starts again.
    pub fn wait_again(&mut self, now: Instant) {
        self.seen = self.seen.map(|_| now);
        self.start_again();
    }

    fn start_again(&mut self) {
        self.looked = None;
        self.is_open = false;
    }

    /// Call this each time that everything the system had to say was heard.
    pub fn look(&mut self, now: Instant) {
        if self.look_at().is_some_and(|at| now >= at) {
            self.is_open = self.looked.is_some();
            self.looked = Some(now);
        }
    }

    /// When a look has something to find.
    pub fn look_at(&self) -> Option<Instant> {
        let seen = self.seen.filter(|_| !self.is_open());
        let looked = self.looked.map(|looked| looked + BETWEEN_LOOKS);
        seen.map(|seen| looked.unwrap_or(seen + TIME_TO_READ))
    }

    /// Whether the person can see the question.
    pub fn is_seen(&self) -> bool {
        self.seen.is_some()
    }

    /// Whether something that begins now counts.
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// How much of the time to read has passed, from 0 to 1. Only for the picture, and 1 only once
    /// something that begins now counts.
    pub fn progress(&self, now: Instant) -> f32 {
        if self.is_open() {
            return 1.0;
        }
        let read_for = self.seen.map(|seen| now.saturating_duration_since(seen));
        read_for.map_or(0.0, |time| {
            (time.as_secs_f32() / TIME_TO_READ.as_secs_f32()).min(0.99)
        })
    }

    /// Whether this counts, also if it doesn't have to wait. Keys that are held down come again and
    /// again, and count only if the first time did.
    pub fn press(&mut self, what: Pressed, is_repeated: bool, is_free: bool) -> bool {
        if is_repeated {
            return self.begun.contains(&what);
        }
        // Nobody says when a key is let go while an input method is at work.
        self.release(what);
        let counts = is_free || self.is_open();
        if counts {
            self.begun.push(what);
        }
        counts
    }

    /// Whether a click that counts isn't over yet.
    pub fn is_clicking(&self) -> bool {
        (self.begun.iter()).any(|begun| matches!(begun, Pressed::Button(_)))
    }

    /// Whether this is the end of something that counts.
    pub fn release(&mut self, what: Pressed) -> bool {
        let count = self.begun.len();
        self.begun.retain(|begun| *begun != what);
        self.begun.len() < count
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const CLICK: Pressed = Pressed::Button(0);
    const ENTER: Pressed = Pressed::Key(28);

    fn after(start: Instant, milliseconds: u64) -> Instant {
        start + Duration::from_millis(milliseconds)
    }

    /// Time goes by, and nothing waits.
    fn look(gate: &mut Gate, now: Instant) {
        gate.look(now);
        if let Some(looked) = gate.looked {
            gate.look(looked + BETWEEN_LOOKS);
        }
    }

    fn press(gate: &mut Gate, what: Pressed, is_repeated: bool, now: Instant) -> bool {
        look(gate, now);
        gate.press(what, is_repeated, false)
    }

    fn is_open(gate: &mut Gate, now: Instant) -> bool {
        look(gate, now);
        gate.is_open()
    }

    #[test]
    fn waits_until_it_could_be_read() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.shown(start);
        // Not in front.
        assert!(!press(&mut gate, CLICK, false, after(start, 9000)));
        gate.focus(true);
        // In front, but nothing has been drawn.
        assert!(!press(&mut gate, CLICK, false, after(start, 9000)));
        gate.shown(start);
        // Drawing again doesn't start the time again.
        gate.shown(after(start, 400));
        assert!(!press(&mut gate, CLICK, false, after(start, 499)));
        // This one began too early.
        assert!(!gate.release(CLICK));
        assert!(press(&mut gate, CLICK, false, after(start, 500)));
        assert!(gate.release(CLICK));
        assert!(!gate.release(CLICK));
    }

    #[test]
    fn the_picture_is_full_exactly_when_a_click_counts() {
        let start = Instant::now();
        let mut gate = Gate::default();
        assert_eq!(gate.progress(after(start, 9000)), 0.0);
        gate.focus(true);
        gate.shown(start);
        let nearly = start + TIME_TO_READ - Duration::from_nanos(1);
        assert!(gate.progress(nearly) < 1.0 && gate.progress(nearly) > 0.9);
        assert!(!press(&mut gate, CLICK, false, nearly));
        // What comes now may have waited.
        let first = start + TIME_TO_READ;
        for now in [
            first,
            first,
            first + BETWEEN_LOOKS - Duration::from_nanos(1),
        ] {
            gate.look(now);
            assert!(gate.progress(now) < 1.0);
            assert!(!gate.press(CLICK, false, false));
        }
        assert_eq!(gate.look_at(), Some(first + BETWEEN_LOOKS));
        gate.look(first + BETWEEN_LOOKS);
        assert_eq!(gate.progress(start + TIME_TO_READ), 1.0);
        assert!(gate.press(CLICK, false, false));
        // The person typed something else, so both begin again.
        gate.wait_again(after(start, 600));
        assert_eq!(gate.progress(after(start, 600)), 0.0);
        assert!(!is_open(&mut gate, after(start, 600)));
    }

    #[test]
    fn held_keys_count_only_if_they_began_in_time() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.focus(true);
        gate.shown(start);
        assert!(!press(&mut gate, ENTER, false, after(start, 100)));
        assert!(!press(&mut gate, ENTER, true, after(start, 900)));
        assert!(!gate.release(ENTER));
        assert!(press(&mut gate, ENTER, false, after(start, 950)));
        assert!(press(&mut gate, ENTER, true, after(start, 990)));
        // Nobody said that it was let go, and now it's pressed too early.
        gate.close();
        assert!(!gate.press(ENTER, false, false) && !gate.press(ENTER, true, false));
    }

    #[test]
    fn waits_again_only_for_what_could_be_seen() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.focus(true);
        gate.wait_again(start);
        assert!(!is_open(&mut gate, after(start, 9000)));
        gate.shown(start);
        gate.wait_again(after(start, 400));
        assert!(!is_open(&mut gate, after(start, 899)));
        assert!(is_open(&mut gate, after(start, 900)));
    }

    #[test]
    fn starts_again_for_each_question_and_each_time_it_comes_back() {
        let start = Instant::now();
        let changes: [fn(&mut Gate); 3] = [
            Gate::close,
            |gate| {
                gate.focus(false);
                gate.focus(true);
            },
            |gate| {
                gate.cover(true);
                gate.cover(false);
            },
        ];
        for change in changes {
            let mut gate = Gate::default();
            gate.focus(true);
            gate.shown(start);
            assert!(press(&mut gate, CLICK, false, after(start, 600)));
            change(&mut gate);
            assert!(!gate.release(CLICK));
            gate.shown(after(start, 700));
            assert!(!press(&mut gate, CLICK, false, after(start, 1199)));
            assert!(press(&mut gate, CLICK, false, after(start, 1200)));
        }
        // Behind another window, no time passes.
        let mut gate = Gate::default();
        gate.focus(true);
        gate.cover(true);
        gate.shown(start);
        assert!(!is_open(&mut gate, after(start, 9000)));
    }
}
