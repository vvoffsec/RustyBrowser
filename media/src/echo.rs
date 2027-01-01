//! Takes the page's own sound out of what the microphone hears, so that the other side of a call doesn't
//! hear itself. Runs in the page's process.

use sonora::config::{AdaptiveDigital, EchoCanceller, GainController2, NoiseSuppression};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::sounds::RATE;

/// What a website wants to be done with the sound of the microphone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cleaning {
    pub echo: bool,
    pub noise: bool,
    /// Makes quiet people louder.
    pub gain: bool,
}

pub struct Cleaner {
    processing: AudioProcessing,
    heard: Vec<f32>,
    played: Vec<f32>,
}

/// It works on 10 milliseconds at a time.
const STEP: usize = RATE as usize / 100;

impl Cleaner {
    /// None if there is nothing to do.
    pub fn new(cleaning: Cleaning) -> Option<Self> {
        let Cleaning { echo, noise, gain } = cleaning;
        if !(echo || noise || gain) {
            return None;
        }
        let config = Config {
            echo_canceller: echo.then(EchoCanceller::default),
            noise_suppression: noise.then(NoiseSuppression::default),
            gain_controller2: gain.then(|| GainController2 {
                adaptive_digital: Some(AdaptiveDigital::default()),
                ..GainController2::default()
            }),
            ..Config::default()
        };
        let sound = StreamConfig::new(RATE, 1);
        let processing = AudioProcessing::builder()
            .config(config)
            .capture_config(sound)
            .render_config(sound)
            .build();
        Some(Self {
            processing,
            heard: vec![],
            played: vec![],
        })
    }

    /// `played` is what the page played in about the same time, and never later than it was heard. Less
    /// than 10 milliseconds are kept for the next time.
    pub fn clean(&mut self, heard: &[f32], played: &[f32]) -> Vec<f32> {
        self.heard.extend(heard);
        self.played.extend(played);
        // It's as long, unless the browser process was wrong.
        self.played.resize(self.heard.len(), 0.);
        let mut clean = vec![];
        let heard = self.heard.as_chunks::<STEP>().0.iter();
        for (heard, played) in heard.zip(self.played.as_chunks::<STEP>().0) {
            let mut step = [0.; STEP];
            let result = self
                .processing
                .process_render_f32(&[played], &mut [&mut [0.; STEP]])
                .and_then(|()| {
                    let step = &mut [&mut step[..]];
                    self.processing.process_capture_f32(&[heard], step)
                });
            clean.extend(if result.is_ok() { &step } else { heard });
        }
        self.heard.drain(..clean.len());
        self.played.drain(..clean.len());
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sounds a bit like speech: noise in syllables.
    fn speech(seed: u32, seconds: usize) -> Vec<f32> {
        let (mut state, mut smooth) = (seed, 0.);
        let samples = 0..seconds * RATE as usize;
        let speech = samples.map(|at| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            smooth += 0.2 * (state as f32 / u32::MAX as f32 - 0.5 - smooth);
            let time = at as f32 / RATE as f32;
            let syllable = (time * (17. + seed as f32 % 5.)).sin().max(0.);
            smooth * syllable
        });
        speech.collect()
    }

    fn loudness(samples: &[f32]) -> f32 {
        (samples.iter().map(|it| it * it).sum::<f32>() / samples.len() as f32).sqrt()
    }

    /// What's left of the last second.
    fn clean(echo: bool, heard: &[f32], played: &[f32]) -> Vec<f32> {
        let cleaning = Cleaning {
            echo,
            noise: true,
            gain: false,
        };
        let mut cleaner = Cleaner::new(cleaning).unwrap();
        let mut result = vec![];
        // Pieces of any length.
        for (heard, played) in heard.chunks(700).zip(played.chunks(700)) {
            result.extend(cleaner.clean(heard, played));
        }
        assert!(heard.len() - result.len() < STEP);
        result.split_off(result.len() - RATE as usize)
    }

    #[test]
    fn the_own_sound_is_taken_out_and_the_person_stays() {
        let played = speech(7, 6);
        // It comes back after 90 milliseconds, and is quieter.
        let late = RATE as usize * 90 / 1000;
        let echo = [&vec![0.; late][..], &played].concat();
        let echo: Vec<_> = echo[..played.len()].iter().map(|it| it * 0.4).collect();
        let before = loudness(&echo[echo.len() - RATE as usize..]);
        let left = loudness(&clean(true, &echo, &played));
        assert!(left < before / 20., "{left} of {before}");
        // Without the echo part, it stays. So nothing else took it out.
        let left = loudness(&clean(false, &echo, &played));
        assert!(left > before / 4., "{left} of {before}");

        let person = speech(11, 6);
        let before = loudness(&person[person.len() - RATE as usize..]);
        let silence = vec![0.; person.len()];
        let left = loudness(&clean(true, &person, &silence));
        assert!(left > before / 4., "{left} of {before}");
    }

    #[test]
    fn who_wants_it_as_it_is_gets_that() {
        let nothing = Cleaning {
            echo: false,
            noise: false,
            gain: false,
        };
        assert!(Cleaner::new(nothing).is_none());
    }
}
