//! When the display shows its next picture, so that motion is as smooth as the display allows:
//! 60 pictures a second on one with 60 Hz, and 144 on one with 144 Hz.

use std::time::{Duration, Instant};

use winit::window::Window;

/// For systems that don't say how fast their display is.
const USUAL: u32 = 60_000;
/// How often to ask for that again. The window may be on another display by then.
const ASK_AGAIN: Duration = Duration::from_secs(1);

/// The display starts a new picture at one of these times after the other.
pub struct Beat {
    one: Instant,
    every: Duration,
    /// What the display says about `every`, and when it was asked.
    said: Duration,
    asked: Instant,
}

impl Beat {
    pub fn of(window: &Window) -> Self {
        Self::new(Instant::now(), rate(window))
    }

    fn new(now: Instant, millihertz: Option<u32>) -> Self {
        // Windows says 0 or 1 Hz for "as the display likes it".
        let rate = millihertz.filter(|rate| *rate > 1_000).unwrap_or(USUAL);
        // Not more often, so that a mistake can't keep the processor busy.
        let every = Duration::from_secs(1_000) / rate.clamp(24_000, 600_000);
        Self {
            one: now,
            every,
            said: every,
            asked: now,
        }
    }

    /// Clocks drift apart and windows move, so this looks again at what the display does.
    pub fn follow(&mut self, window: &Window, now: Instant) {
        if now.saturating_duration_since(self.asked) >= ASK_AGAIN {
            self.hear(now, rate(window));
        }
        if let Some((one, every)) = measured() {
            self.measure(one, every);
        }
    }

    fn hear(&mut self, now: Instant, millihertz: Option<u32>) {
        let new = Self::new(now, millihertz);
        if new.said == self.said {
            self.asked = now;
        } else {
            *self = new;
        }
    }

    /// With several displays, Windows may mean another one. But it also says 29 Hz for 29.97.
    fn measure(&mut self, one: Instant, every: Duration) {
        if (every.as_secs_f64() / self.said.as_secs_f64() - 1.0).abs() < 0.035 {
            (self.one, self.every) = (one, every);
        }
    }

    /// The first one after `now`.
    pub fn next(&self, now: Instant) -> Instant {
        let passed = now.saturating_duration_since(self.one).as_nanos();
        let part = Duration::from_nanos((passed % self.every.as_nanos()) as u64);
        now + (self.every - part)
    }

    /// When the program has to wake up: at `picture` if one waits to be drawn then, and for what
    /// happens `later` by itself. Never right now, so that a mistake can't keep the processor busy.
    pub fn wake_at(
        &self,
        now: Instant,
        picture: Option<Instant>,
        later: Option<Instant>,
    ) -> Option<Instant> {
        let later = later.map(|at| self.next(at.max(now)));
        picture
            .filter(|at| *at > now)
            .into_iter()
            .chain(later)
            .min()
    }
}

fn rate(window: &Window) -> Option<u32> {
    window.current_monitor()?.refresh_rate_millihertz()
}

/// When Windows last put all windows together on the screen, and how often it does.
#[cfg(windows)]
fn measured() -> Option<(Instant, Duration)> {
    use windows_sys::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    let mut timing = DWM_TIMING_INFO {
        cbSize: size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    let (mut count, mut per_second) = (0, 0);
    // SAFETY: these only write to the places they get, and `cbSize` says how big the first one is.
    let is_known = unsafe {
        DwmGetCompositionTimingInfo(std::ptr::null_mut(), &raw mut timing) >= 0
            && QueryPerformanceFrequency(&raw mut per_second) != 0
            && QueryPerformanceCounter(&raw mut count) != 0
    };
    let now = Instant::now();
    let every = i64::try_from(timing.qpcRefreshPeriod).ok()?;
    if !is_known || every <= 0 || per_second <= 0 {
        return None;
    }
    let time = |counts: i64| Duration::try_from_secs_f64(counts as f64 / per_second as f64).ok();
    // The last one may be long ago, or the next one.
    let passed = count
        .wrapping_sub_unsigned(timing.qpcVBlank)
        .rem_euclid(every);
    let every = time(every).filter(|every| !every.is_zero())?;
    Some((now.checked_sub(time(passed)?)?, every))
}

#[cfg(not(windows))]
fn measured() -> Option<(Instant, Duration)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_one_picture_for_each_that_the_display_shows() {
        let start = Instant::now();
        for (rate, count) in [
            (Some(60_000), 60),
            (Some(144_000), 144),
            (Some(240_000), 240),
            // What isn't known, and what can't be right.
            (None, 60),
            (Some(0), 60),
            (Some(1_000), 60),
            (Some(u32::MAX), 600),
        ] {
            let beat = Beat::new(start, rate);
            // The program always wakes a little late, which must not add up.
            let late = Duration::from_micros(300);
            let mut now = start + late;
            for _ in 0..count {
                now = beat.next(now) + late;
            }
            let off = (now - start).as_secs_f64() - 1.0;
            assert!((0.0..0.001).contains(&off), "{rate:?}: {off}");
        }
    }

    #[test]
    fn the_next_one_is_never_now_and_never_far() {
        let start = Instant::now() + Duration::from_secs(1);
        let beat = Beat::new(start, Some(144_000));
        let year = Duration::from_secs(31_000_000);
        for now in [start, start + beat.every, start + year, start - beat.every] {
            let next = beat.next(now);
            assert!(next > now && next <= now + beat.every);
        }
    }

    #[test]
    fn follows_the_display() {
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        let mut beat = Beat::new(start, Some(59_000));
        // What was measured stays while the display says the same.
        let exact = Duration::from_micros(16_683);
        beat.measure(start, exact);
        beat.hear(later, Some(59_000));
        assert_eq!((beat.every, beat.one, beat.asked), (exact, start, later));
        // This is another display.
        beat.measure(later, Duration::from_micros(6_944));
        assert_eq!(beat.every, exact);
        beat.hear(later, Some(144_000));
        assert_eq!(beat.every, Duration::from_secs(1) / 144);
        for (said, really) in [(23, 23.976), (29, 29.97), (143, 143.86)] {
            let mut beat = Beat::new(start, Some(said * 1_000));
            let every = Duration::from_secs_f64(1.0 / really);
            beat.measure(later, every);
            assert_eq!(beat.every, every);
        }
    }

    #[test]
    fn whatever_waits_is_never_forgotten() {
        let now = Instant::now();
        let beat = Beat::new(now, Some(144_000));
        let soon = now + Duration::from_millis(3);
        let far = now + Duration::from_secs(9);
        assert_eq!(beat.wake_at(now, None, None), None);
        assert_eq!(beat.wake_at(now, Some(soon), None), Some(soon));
        assert_eq!(beat.wake_at(now, Some(soon), Some(far)), Some(soon));
        // Also what was due before.
        let wake_at = beat.wake_at(far, None, Some(now)).unwrap();
        assert!(wake_at > far && wake_at <= far + beat.every);
    }

    /// Whatever Windows says here can be used.
    #[test]
    fn the_real_display_makes_sense() {
        if let Some((one, every)) = measured() {
            println!("one picture in {every:?}");
            assert!(one <= Instant::now() && one.elapsed() < every + Duration::from_secs(1));
        }
    }
}
