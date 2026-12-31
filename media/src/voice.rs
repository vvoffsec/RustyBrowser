//! Where the sound of a player goes.

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

pub trait Voice: Send + Sync {
    /// How many samples per second it takes, for each ear.
    fn rate(&self) -> u32;
    fn push(&self, samples: Vec<[f32; 2]>);
    fn play(&self, is_playing: bool);
    /// Drops everything that wasn't played yet, and starts to count from zero.
    fn clear(&self);
    fn set_volume(&self, volume: f32);
    /// How many samples were played since the last call of `clear`.
    fn played(&self) -> u64;
    /// How many samples have left the queue since then. They are heard a bit later.
    fn taken(&self) -> u64;
    /// How often the queue was empty although it played.
    fn missed(&self) -> u64;
}

type Open = fn() -> Option<Box<dyn Voice>>;

static SPEAKERS: OnceLock<Open> = OnceLock::new();

/// Says how to reach the speakers. Without this, all sound is played silently.
pub fn set_speakers(open: Open) {
    let _ = SPEAKERS.set(open);
}

pub fn open() -> Box<dyn Voice> {
    SPEAKERS
        .get()
        .and_then(|open| open())
        .unwrap_or_else(|| Box::new(Silence::default()))
}

/// Takes as long as real speakers.
#[derive(Default)]
struct Silence(Mutex<Silent>);

#[derive(Default)]
struct Silent {
    pushed: u64,
    played: u64,
    since: Option<Instant>,
}

const RATE: u32 = 48_000;

impl Silent {
    fn update(&mut self) {
        if let Some(since) = &mut self.since {
            let now = Instant::now();
            let passed = now.duration_since(*since).as_secs_f64() * f64::from(RATE);
            // A part of a sample stays for the next time.
            if passed >= 1. {
                self.played = (self.played + passed as u64).min(self.pushed);
                *since = now;
            }
        }
    }
}

impl Silence {
    fn with<T>(&self, action: impl FnOnce(&mut Silent) -> T) -> T {
        let mut silent = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        silent.update();
        action(&mut silent)
    }
}

impl Voice for Silence {
    fn rate(&self) -> u32 {
        RATE
    }

    fn push(&self, samples: Vec<[f32; 2]>) {
        self.with(|silent| silent.pushed += samples.len() as u64);
    }

    fn play(&self, is_playing: bool) {
        self.with(|silent| silent.since = is_playing.then(Instant::now));
    }

    fn clear(&self) {
        self.with(|silent| (silent.pushed, silent.played) = (0, 0));
    }

    fn set_volume(&self, _: f32) {}

    fn played(&self) -> u64 {
        self.with(|silent| silent.played)
    }

    fn taken(&self) -> u64 {
        self.played()
    }

    fn missed(&self) -> u64 {
        0
    }
}

/// Another voice can take over from the one that was there first.
pub struct Route(Mutex<Box<dyn Voice>>);

impl Route {
    pub fn new(voice: Box<dyn Voice>) -> Self {
        Self(Mutex::new(voice))
    }

    pub fn change(&self, voice: Box<dyn Voice>) {
        *self.voice() = voice;
    }

    fn voice(&self) -> MutexGuard<'_, Box<dyn Voice>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Voice for Route {
    fn rate(&self) -> u32 {
        self.voice().rate()
    }

    fn push(&self, samples: Vec<[f32; 2]>) {
        self.voice().push(samples);
    }

    fn play(&self, is_playing: bool) {
        self.voice().play(is_playing);
    }

    fn clear(&self) {
        self.voice().clear();
    }

    fn set_volume(&self, volume: f32) {
        self.voice().set_volume(volume);
    }

    fn played(&self) -> u64 {
        self.voice().played()
    }

    fn taken(&self) -> u64 {
        self.voice().taken()
    }

    fn missed(&self) -> u64 {
        self.voice().missed()
    }
}
