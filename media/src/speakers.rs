//! Plays the sound of all pages, in the browser process.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, OutputCallbackInfo, Stream, StreamConfig};
use log::warn;

use crate::sounds::{Mixer, RATE};

/// The speakers are let go when nothing has played for this long.
const LINGER: Duration = Duration::from_secs(5);
/// How long to wait before the speakers are tried again.
const RETRY: Duration = Duration::from_secs(3);
/// Without speakers, this much sound is dropped at a time.
const SILENT_STEP: Duration = Duration::from_millis(10);

pub fn mixer() -> MutexGuard<'static, Mixer> {
    static MIXER: OnceLock<Mutex<Mixer>> = OnceLock::new();
    MIXER
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

enum Event {
    /// Something wants to play.
    Wake,
    /// The speakers were unplugged, or others were chosen. The number is that of the stream, because
    /// this can come late.
    Lost(u32),
}

static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();

pub fn wake() {
    let events = EVENTS.get_or_init(|| {
        let (sender, events) = mpsc::channel();
        let for_stream = sender.clone();
        let result = thread::Builder::new()
            .name("Speakers".to_owned())
            .spawn(move || {
                while events.recv().is_ok() {
                    play(&events, &for_stream);
                }
            });
        if let Err(error) = result {
            warn!("There's no sound: {error}");
        }
        sender
    });
    let _ = events.send(Event::Wake);
}

/// Returns when nothing plays any more.
fn play(events: &mpsc::Receiver<Event>, sender: &Sender<Event>) {
    let mut stream = None;
    let mut number = 0;
    let mut tried: Option<Instant> = None;
    let mut last_played = Instant::now();
    let mut dropped = Instant::now();
    loop {
        if stream.is_none() && tried.is_none_or(|tried| tried.elapsed() >= RETRY) {
            tried = Some(Instant::now());
            number += 1;
            stream = open(sender.clone(), number)
                .inspect_err(|error| warn!("The speakers can't be used: {error}"))
                .ok();
            dropped = Instant::now();
        }
        let pause = if stream.is_some() {
            LINGER / 5
        } else {
            SILENT_STEP
        };
        match events.recv_timeout(pause) {
            Ok(Event::Lost(lost)) if lost == number => {
                // If they worked for a while, others are opened at once.
                stream = None;
                dropped = Instant::now();
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let mut mixer = mixer();
        if mixer.is_playing() {
            last_played = Instant::now();
        } else if last_played.elapsed() >= LINGER {
            return;
        }
        if stream.is_none() {
            // Videos go on without speakers.
            let frames = frames_since(&mut dropped, Instant::now());
            mixer.fill(&mut vec![0.; frames * 2], Duration::ZERO);
        }
    }
}

/// How much sound belongs into this time, but at most a second. What is less than a whole frame
/// counts the next time, because a page can make this happen as often as it wants.
fn frames_since(last: &mut Instant, now: Instant) -> usize {
    let passed = now.duration_since(*last);
    if passed >= Duration::from_secs(1) {
        *last = now;
        return RATE as usize;
    }
    let frames = (passed.as_secs_f64() * f64::from(RATE)) as u32;
    *last += Duration::from_secs(1) * frames / RATE;
    frames as usize
}

fn open(sender: Sender<Event>, number: u32) -> Result<Stream, cpal::Error> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| cpal::Error::from(ErrorKind::DeviceNotAvailable))?;
    let config = StreamConfig {
        channels: 2,
        sample_rate: RATE,
        buffer_size: BufferSize::Default,
    };
    let stream = device.build_output_stream(
        config,
        |output: &mut [f32], info: &OutputCallbackInfo| {
            let times = info.timestamp();
            mixer().fill(output, times.playback.duration_since(times.callback));
        },
        move |error| match error.kind() {
            // It goes on by itself.
            ErrorKind::Xrun | ErrorKind::RealtimeDenied => {}
            _ => {
                let _ = sender.send(Event::Lost(number));
            }
        },
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_goes_on_however_often_it_is_asked_for() {
        let start = Instant::now();
        for step in [Duration::from_micros(3), Duration::from_millis(10)] {
            let (mut last, mut now, mut frames) = (start, start, 0);
            while now < start + Duration::from_millis(500) {
                now += step;
                frames += frames_since(&mut last, now);
            }
            assert!((23_990..=24_010).contains(&frames), "{frames}");
        }
    }
}
