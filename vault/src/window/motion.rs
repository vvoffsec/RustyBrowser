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
use egui::{Id, Rect, Ui};

/// How often to draw while something moves.
pub const FRAME: Duration = Duration::from_millis(16);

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

/// Starts gently and ends gently. Everything that moves goes through this or [`heavy`].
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
    part_of(ui, passed, seconds)
}

/// The same with the seconds that egui counts, for what doesn't know the time otherwise.
pub fn part_since(ui: &Ui, start: Option<f64>, seconds: f32) -> f32 {
    let passed = start.map(|start| (ui.input(|input| input.time) - start) as f32);
    part_of(ui, passed, seconds)
}

fn part_of(ui: &Ui, passed: Option<f32>, seconds: f32) -> f32 {
    let Some(passed) = passed.filter(|_| !is_still(ui)) else {
        return 1.0;
    };
    let part = (passed / seconds).clamp(0.0, 1.0);
    if part < 1.0 {
        go_on(ui);
    }
    part
}

#[derive(Clone, Copy)]
struct Tween {
    from: f32,
    to: f32,
    start: f64,
}

/// Follows `target` with a delay, such as when the pointer comes and goes. For small things only:
/// egui forgets where it was whenever a secret leaves the screen, and then it's at its end.
pub fn follow(ui: &Ui, id: Id, target: f32, seconds: f32) -> f32 {
    let time = ui.input(|input| input.time);
    let id = id.with("motion");
    let at = |it: &Tween| {
        let part = ((time - it.start) as f32 / seconds).clamp(0.0, 1.0);
        (it.from + (it.to - it.from) * ease(part), part)
    };
    let before = ui.data(|data| data.get_temp::<Tween>(id));
    let still = Tween {
        from: target,
        to: target,
        start: time - f64::from(seconds),
    };
    let tween = match before {
        Some(tween) if tween.to == target => tween,
        Some(tween) if !is_still(ui) => Tween {
            from: at(&tween).0,
            to: target,
            start: time,
        },
        _ => still,
    };
    ui.data_mut(|data| data.insert_temp(id, tween));
    let (value, part) = at(&tween);
    if part < 1.0 {
        go_on(ui);
    }
    value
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
}
