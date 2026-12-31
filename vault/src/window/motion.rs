//! Everything that moves in the window. Motion says that something has changed, and where it went.
//! It always ends by itself, and nothing is drawn again once it has.
//!
//! What it must never do:
//! - Keep a secret on the screen for longer. Secrets appear with motion, and vanish at once.
//! - Move or hide the text or the buttons of a question. They are where they belong from the first
//!   picture on.
//! - Tell anything about a secret, such as how long it is.

use std::time::{Duration, Instant};

/// Like [`ease`], but for something heavy, which takes longer to get going and to stop.
pub use egui::emath::easing::cubic_in_out as heavy;
use egui::{Id, Rect, Ui, Vec2};

/// When to draw again while something moves. The system's side then waits for the next picture of the
/// display, so this only has to be shorter than any display takes for one.
pub const FRAME: Duration = Duration::from_millis(1);

pub const HOVER: f32 = 0.14;
pub const CHANGE: f32 = 0.26;
pub const ENTER: f32 = 0.28;

/// Whether the person has asked their system for less motion. The view says so in each pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct IsStill(pub bool);

/// How much of the time has passed that a question has to be visible before its buttons work, from
/// 0 to 1. The view says so in each pass.
#[derive(Clone, Copy, PartialEq)]
pub struct Ready(pub f32);

fn told<T: Clone + Send + Sync + 'static>(ui: &Ui) -> Option<T> {
    ui.data(|data| data.get_temp(Id::NULL))
}

pub fn is_still(ui: &Ui) -> bool {
    told::<IsStill>(ui).is_some_and(|it| it.0)
}

pub fn ready(ui: &Ui) -> f32 {
    let ready = told::<Ready>(ui).map_or(1.0, |it| it.0);
    if is_still(ui) { ready.floor() } else { ready }
}

/// Draws the next picture soon, but not right now, as egui would do by itself.
pub fn go_on(ui: &Ui) {
    ui.request_repaint_after(FRAME);
}

/// Starts gently and ends gently. Everything that moves goes through this or [`heavy`], or is a
/// [`Glide`].
pub fn ease(part: f32) -> f32 {
    let part = part.clamp(0.0, 1.0);
    part * part * (3.0 - 2.0 * part)
}

/// The part of `whole` between `start` and `end`, for one step of something longer.
pub fn step(whole: f32, start: f32, end: f32) -> f32 {
    egui::remap_clamp(whole, start..=end, 0.0..=1.0)
}

/// How far something is that began at `start` and takes `seconds`, from 0 to 1. Asks for the next
/// picture until it's over.
pub fn part(ui: &Ui, now: Instant, start: Option<Instant>, seconds: f32) -> f32 {
    let passed = start.map(|start| now.saturating_duration_since(start).as_secs_f32());
    let Some(passed) = passed.filter(|_| !is_still(ui)) else {
        return 1.0;
    };
    let part = (passed / seconds).clamp(0.0, 1.0);
    if part < 1.0 {
        go_on(ui);
    }
    part
}

/// Something that goes from one place to another, and may turn back on the way.
#[derive(Clone, Copy)]
pub struct Tween {
    from: f32,
    to: f32,
    start: f64,
}

impl Tween {
    /// It's at `place` and stays there.
    pub const fn resting(place: f32) -> Self {
        Self {
            from: place,
            to: place,
            start: f64::NEG_INFINITY,
        }
    }

    /// If it's at 1 or on its way there, it starts from 0 again.
    pub fn come_again(&mut self) {
        if self.to == 1.0 {
            *self = Self::resting(0.0);
        }
    }

    /// Where it is now on its way to `target`.
    pub fn follow(&mut self, ui: &Ui, target: f32, seconds: f32) -> f32 {
        let time = ui.input(|input| input.time);
        let part = |start| ((time - start) as f32 / seconds).clamp(0.0, 1.0);
        let at = |it: &Self| it.from + (it.to - it.from) * ease(part(it.start));
        if is_still(ui) {
            *self = Self::resting(target);
        } else if self.to != target {
            *self = Self {
                from: at(self),
                to: target,
                start: time,
            };
        }
        if part(self.start) < 1.0 {
            go_on(ui);
        }
        at(self)
    }
}

/// Follows `target` with a delay, such as when the pointer comes and goes. For small things only:
/// egui forgets where it was whenever a secret leaves the screen, and then it's at its end.
pub fn follow(ui: &Ui, id: Id, target: f32, seconds: f32) -> f32 {
    let id = id.with("motion");
    let before = ui.data(|data| data.get_temp(id));
    let mut tween = before.unwrap_or(Tween::resting(target));
    let value = tween.follow(ui, target, seconds);
    ui.data_mut(|data| data.insert_temp(id, tween));
    value
}

/// Follows a place that jumps again and again, such as where the next letter goes. It starts and ends
/// gently, but doesn't stop at each letter as a [`Tween`] would: it keeps its speed when the place
/// jumps on the way. That's how a spring moves that is damped just enough not to swing.
#[derive(Clone, Copy)]
pub struct Glide {
    to: Vec2,
    /// How far it was from there at `start`, and how fast it went.
    away: Vec2,
    speed: Vec2,
    start: f64,
    /// How hard the spring pulls. With 90, one jump takes about a twentieth of a second.
    pull: f32,
}

impl Glide {
    pub const fn resting(place: Vec2, pull: f32) -> Self {
        Self {
            to: place,
            away: Vec2::ZERO,
            speed: Vec2::ZERO,
            start: f64::NEG_INFINITY,
            pull,
        }
    }

    /// Later than this after the start, nobody can see that it's still moving.
    fn glides(&self, time: f64) -> bool {
        (time - self.start) * f64::from(self.pull) < 9.0
    }

    /// How far away it is, and how fast it goes.
    fn at(&self, time: f64) -> (Vec2, Vec2) {
        if !self.glides(time) {
            return (Vec2::ZERO, Vec2::ZERO);
        }
        let passed = (time - self.start) as f32;
        let push = self.speed + self.away * self.pull;
        let left = (-self.pull * passed).exp();
        let away = (self.away + push * passed) * left;
        (away, push * left - away * self.pull)
    }

    fn go(&mut self, time: f64, target: Vec2) {
        let (away, speed) = self.at(time);
        *self = Self {
            to: target,
            away: away + self.to - target,
            speed,
            start: time,
            ..*self
        };
    }

    /// Where it is now on its way to `target`.
    pub fn follow(&mut self, ui: &Ui, target: Vec2) -> Vec2 {
        let time = ui.input(|input| input.time);
        if is_still(ui) {
            *self = Self::resting(target, self.pull);
        } else if self.to != target {
            self.go(time, target);
        }
        if self.glides(time) {
            go_on(ui);
        }
        self.to + self.at(time).0
    }
}

/// Room for something big that comes in: it gets clearer and moves up to `place`.
pub fn enter(ui: &mut Ui, name: &str, place: Rect, part: f32) -> Ui {
    let part = ease(part);
    let place = place.with_min_y(place.top() + 10.0 * (1.0 - part));
    let mut ui = ui.new_child(egui::UiBuilder::new().id_salt(name).max_rect(place));
    ui.multiply_opacity(part);
    ui
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_ends_where_it_should() {
        for curve in [ease, heavy] {
            assert_eq!((curve(0.0), curve(1.0)), (0.0, 1.0));
            let places = (0..=100).map(|place| curve(place as f32 / 100.0));
            assert!(places.is_sorted());
            // No jerk at the start, and none at the end.
            assert!(curve(0.01) < 0.001 && curve(0.99) > 0.999);
        }
        assert_eq!(step(0.2, 0.4, 0.8), 0.0);
        assert!((step(0.6, 0.4, 0.8) - 0.5).abs() < 0.001);
        assert_eq!(step(0.9, 0.4, 0.8), 1.0);
    }
    #[test]
    fn a_glide_never_jerks() {
        let step = 0.001;
        for pull in [45.0_f32, 90.0] {
            let mut glide = Glide::resting(Vec2::ZERO, pull);
            let (mut time, mut place, mut speed) = (0.0, 0.0, 0.0_f32);
            // Somebody types and then deletes quickly, faster than it can follow.
            for letter in [1, 2, 3, 4, 5, 4, 3, 2, 1, 1, 1, 1] {
                glide.go(time, Vec2::new(letter as f32 * 10.0, 0.0));
                for _ in 0..60 {
                    time += step;
                    let (away, _) = glide.at(time);
                    let now = glide.to.x + away.x;
                    let new = (now - place) / step as f32;
                    // Neither a jump, nor a sudden stop.
                    assert!((now - place).abs() < 0.5, "{place} to {now}");
                    assert!((new - speed).abs() < 0.03 * pull * pull, "{speed} to {new}");
                    (place, speed) = (now, new);
                }
            }
            assert!((place - 10.0).abs() < 0.01);
        }
    }
}
