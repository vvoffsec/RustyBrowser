/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Lets the text caret glide to its next place instead of jumping there.

use servo_base::text::Utf32CodeUnits;
use webrender_api::units::{LayoutPoint, LayoutVector2D};

/// The id of the text node that the caret is in, and the character that it's in front of.
type Position = (usize, Utf32CodeUnits);

/// How hard the spring pulls. One jump takes about a twentieth of a second, so that it keeps up with
/// somebody who types fast. The one in the address bar and the vault is as quick, in
/// `vault/src/window/look.rs`.
const PULL: f32 = 90.0;
/// When nobody can see that it's still moving, in seconds.
const GLIDES_FOR: f64 = 0.1;

/// A caret on its way. It moves like a spring that is damped just enough not to swing: it starts and
/// ends gently, and keeps its speed when its place changes on the way, so that it doesn't stop at each
/// letter.
pub(crate) struct Caret {
    position: Position,
    pub(super) place: LayoutPoint,
    /// How far it was from there at `start`, and how fast it went.
    away: LayoutVector2D,
    speed: LayoutVector2D,
    start: f64,
}

impl Caret {
    /// The caret that is at `place` now, after it was `last` in the display list before. It only glides
    /// when it moves within its text. When the text itself moves, it stays with it.
    pub(crate) fn after(
        last: Option<Self>,
        position: Position,
        place: LayoutPoint,
        now: f64,
    ) -> Self {
        match last {
            Some(last) if last.position == position && last.place == place && last.start <= now => {
                last
            }
            Some(last) if last.position.0 == position.0 && last.position.1 != position.1 => {
                let (away, speed) = last.motion(now);
                Self {
                    position,
                    place,
                    away: away + (last.place - place),
                    speed,
                    start: now,
                }
            }
            _ => Self {
                position,
                place,
                away: LayoutVector2D::zero(),
                speed: LayoutVector2D::zero(),
                start: f64::NEG_INFINITY,
            },
        }
    }

    /// `document.open()` sets the timeline back to zero, so `now` can be before the start.
    pub(crate) fn glides(&self, now: f64) -> bool {
        (0.0..GLIDES_FOR).contains(&(now - self.start))
    }

    /// How far it still is from its place.
    pub(crate) fn away(&self, now: f64) -> LayoutVector2D {
        self.motion(now).0
    }

    /// How far it still is from its place, and how fast it goes.
    fn motion(&self, now: f64) -> (LayoutVector2D, LayoutVector2D) {
        if !self.glides(now) {
            return (LayoutVector2D::zero(), LayoutVector2D::zero());
        }
        let passed = (now - self.start) as f32;
        let push = self.speed + self.away * PULL;
        let left = (-PULL * passed).exp();
        let away = (self.away + push * passed) * left;
        (away, push * left - away * PULL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: usize, letter: u32) -> (Position, LayoutPoint) {
        let place = LayoutPoint::new(letter as f32 * 10.0, 5.0);
        ((text, Utf32CodeUnits(letter)), place)
    }

    fn resting(text: usize, letter: u32) -> Option<Caret> {
        let (position, place) = at(text, letter);
        Some(Caret::after(None, position, place, 0.0))
    }

    #[test]
    fn it_glides_to_the_next_letter_and_stops_there() {
        let (position, place) = at(1, 1);
        let mut caret = Caret::after(resting(1, 0), position, place, 1.0);
        assert_eq!(caret.away(1.0).x, -10.0);
        let mut last = -10.0;
        for step in 1..20 {
            let now = 1.0 + f64::from(step) * 0.005;
            // A display list of its own for each frame changes nothing.
            caret = Caret::after(Some(caret), position, place, now);
            assert!(caret.glides(now));
            let away = caret.away(now).x;
            assert!(last < away && away < 0.0, "{away} after {last}");
            last = away;
        }
        assert!(last > -0.02, "{last}");
        assert!(!caret.glides(1.11));
        assert_eq!(caret.away(1.11), LayoutVector2D::zero());
    }

    #[test]
    fn it_rests_when_the_time_goes_back() {
        let (position, place) = at(1, 1);
        let caret = Caret::after(resting(1, 0), position, place, 100.0);
        let caret = Caret::after(Some(caret), position, place, 0.01);
        assert!(!caret.glides(0.01));
        assert_eq!(caret.away(0.01), LayoutVector2D::zero());
        // Nor does it glide once more when the old time comes again.
        let caret = Caret::after(Some(caret), position, place, 100.05);
        assert!(!caret.glides(100.05));
    }

    #[test]
    fn it_does_not_stop_at_each_letter() {
        let (position, place) = at(1, 1);
        let caret = Caret::after(resting(1, 0), position, place, 1.0);
        let (away, speed) = caret.motion(1.02);
        let (position, place) = at(1, 2);
        let caret = Caret::after(Some(caret), position, place, 1.02);
        let next = caret.motion(1.02);
        assert!((next.0.x - (away.x - 10.0)).abs() < 0.001);
        assert!(speed.x > 100.0 && (next.1.x - speed.x).abs() < 0.01);
    }

    #[test]
    fn it_stays_with_a_text_that_moves_and_does_not_glide_to_another() {
        let ((position, place), (other, _)) = (at(1, 1), at(2, 3));
        let moved = Caret::after(resting(1, 1), position, place + place.to_vector(), 1.0);
        assert!(!moved.glides(1.0));
        assert!(!Caret::after(Some(moved), other, place, 1.0).glides(1.0));
    }
}
