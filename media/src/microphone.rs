//! Listens with the microphone, in the browser process.

use std::mem;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Data, ErrorKind, InputCallbackInfo, SampleFormat, Stream};
use log::warn;

use crate::sound::{Converter, MOST_CHANNELS, Samples};
use crate::sounds::RATE;

/// What comes from it, in this order.
#[derive(Debug)]
pub enum Heard {
    Started,
    /// For one ear, `RATE` times per second.
    Samples(Vec<f32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// There is no microphone.
    Missing,
    /// Another program has it, or the system doesn't allow it.
    Busy,
}

/// How many pieces, of at least 10 milliseconds, can wait for somebody who doesn't take them. The rest
/// is dropped.
const MOST_WAITING: usize = 20;

/// How long it waits before it opens the microphone again. Some systems change several things at once.
const PAUSE: Duration = Duration::from_millis(100);
/// It gives up if the microphone changes that often in a row, each time within `SHORT`.
const MOST_TRIES: usize = 5;
const SHORT: Duration = Duration::from_secs(2);

/// Runs `end` when it's dropped, so also if a thread can't start or panics.
pub(crate) struct Ending<F: FnOnce(Option<Failure>)> {
    failure: Option<Failure>,
    end: Option<F>,
}

impl<F: FnOnce(Option<Failure>)> Ending<F> {
    pub(crate) fn new(end: F) -> Self {
        Self {
            failure: Some(Failure::Busy),
            end: Some(end),
        }
    }

    /// It was on, or nobody wants it any more.
    pub(crate) fn is_fine(&mut self) {
        self.failure = None;
    }

    /// Says why, unless it was on.
    pub(crate) fn fail(&mut self, failure: Failure) {
        self.failure = self.failure.and(Some(failure));
    }
}

impl<F: FnOnce(Option<Failure>)> Drop for Ending<F> {
    fn drop(&mut self) {
        if let Some(end) = self.end.take() {
            end(self.failure);
        }
    }
}

/// What the microphone's thread waits for.
enum Change {
    Stop,
    /// The system has another usual microphone now, such as after this one was pulled out. Or this one
    /// works in another way.
    Device,
}

/// Dropping it turns the microphone off, also if nobody takes the samples.
pub struct Listening(Sender<Change>);

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = self.0.send(Change::Stop);
    }
}

/// Turns it on. `take` gets everything and says whether it wants more. It may wait. `end` runs once the
/// microphone is off again, and hears why if it never was on.
pub fn listen(
    mut take: impl FnMut(Heard) -> bool + Send + 'static,
    end: impl FnOnce(Option<Failure>) + Send + 'static,
) -> Listening {
    let (sender, changes) = mpsc::channel();
    let to_self = sender.clone();
    let mut ending = Ending::new(end);
    let run = move || {
        let (pieces, arriving) = mpsc::sync_channel::<Samples>(MOST_WAITING);
        // It has to stay on this thread.
        let mut stream = match open(&pieces, &to_self, &changes) {
            Ok(Some(stream)) => stream,
            Ok(None) => return ending.is_fine(),
            Err(error) => {
                warn!("The microphone can't be used: {error}");
                return ending.fail(match error.kind() {
                    ErrorKind::DeviceNotAvailable | ErrorKind::HostUnavailable => Failure::Missing,
                    _ => Failure::Busy,
                });
            }
        };
        let taken = Listening(to_self.clone());
        let taker = move || {
            // Turns it off at the end.
            let _taken = taken;
            let mut converter = Converter::new(RATE);
            let mut wants_more = take(Heard::Started);
            while wants_more && let Ok(samples) = arriving.recv() {
                let sound = converter.convert(&samples);
                let middle = sound.iter().map(|[left, right]| (left + right) / 2.);
                wants_more = take(Heard::Samples(middle.collect()));
            }
        };
        if let Err(error) = thread::Builder::new().spawn(taker) {
            warn!("The microphone can't be used: {error}");
            return;
        }
        ending.is_fine();
        let (mut tries, mut start) = (0, Instant::now());
        while let Ok(Change::Device) = changes.recv() {
            drop(stream);
            tries = if start.elapsed() < SHORT {
                tries + 1
            } else {
                0
            };
            if tries > MOST_TRIES {
                return warn!("The microphone never stays the same");
            }
            if !rest(&changes) {
                return;
            }
            stream = match open(&pieces, &to_self, &changes) {
                Ok(Some(stream)) => stream,
                Ok(None) => return,
                Err(error) => return warn!("The microphone has stopped: {error}"),
            };
            start = Instant::now();
        }
    };
    if let Err(error) = thread::Builder::new()
        .name("Microphone".to_owned())
        .spawn(run)
    {
        warn!("The microphone can't be used: {error}");
    }
    Listening(sender)
}

/// Waits until nothing changes any more. False if it has to stop.
fn rest(changes: &Receiver<Change>) -> bool {
    loop {
        match changes.recv_timeout(PAUSE) {
            Ok(Change::Device) => {}
            Ok(Change::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => return true,
        }
    }
}

/// None if nobody wants it any more.
fn open(
    pieces: &SyncSender<Samples>,
    changes: &Sender<Change>,
    stops: &Receiver<Change>,
) -> Result<Option<Stream>, cpal::Error> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or_else(|| cpal::Error::from(ErrorKind::DeviceNotAvailable))?;
    // Otherwise it would only hear silence.
    #[cfg(target_os = "macos")]
    if !crate::camera::macos::may_hear() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    // The system may have asked the person, and the page can be gone by now.
    if let Ok(Change::Stop) | Err(TryRecvError::Disconnected) = stops.try_recv() {
        return Ok(None);
    }
    // Not every system converts what comes in.
    let usual = device.default_input_config()?;
    let (format, config) = (usual.sample_format(), usual.config());
    let (channels, rate) = (usize::from(config.channels), config.sample_rate);
    // Of very many, only the first ones belong to a person.
    let kept = if channels > MOST_CHANNELS {
        2
    } else {
        channels
    };
    // Some devices hand out very few at once.
    let enough = rate as usize / 100 * kept;
    let (pieces, changes) = (pieces.clone(), changes.clone());
    let mut gathered = vec![];
    let stream = device.build_input_stream_raw(
        config,
        format,
        move |data: &Data, _: &InputCallbackInfo| {
            gathered.extend(first_channels(&values(data), channels, kept));
            if gathered.len() < enough {
                return;
            }
            let samples = Samples {
                values: mem::take(&mut gathered),
                channels: kept,
                rate,
            };
            if samples.is_valid() {
                // This thread mustn't wait.
                let _ = pieces.try_send(samples);
            }
        },
        move |error| match error.kind() {
            ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => {}
            ErrorKind::StreamInvalidated | ErrorKind::DeviceNotAvailable => {
                let _ = changes.send(Change::Device);
            }
            _ => {
                let _ = changes.send(Change::Stop);
            }
        },
        None,
    )?;
    stream.play()?;
    Ok(Some(stream))
}

/// The first few of all channels, which take turns.
fn first_channels(values: &[f32], all: usize, kept: usize) -> impl Iterator<Item = f32> {
    let times = values.chunks_exact(all);
    times.flat_map(move |time| time[..kept].iter().copied())
}

fn values(data: &Data) -> Vec<f32> {
    fn all<T: cpal::SizedSample>(data: &Data) -> Vec<f32>
    where
        f32: cpal::FromSample<T>,
    {
        let values = data.as_slice::<T>().unwrap_or_default().iter();
        values
            .map(|value| <f32 as cpal::FromSample<T>>::from_sample_(*value))
            .collect()
    }
    match data.sample_format() {
        SampleFormat::F32 => all::<f32>(data),
        SampleFormat::F64 => all::<f64>(data),
        SampleFormat::I16 => all::<i16>(data),
        SampleFormat::I24 => all::<cpal::I24>(data),
        SampleFormat::I32 => all::<i32>(data),
        SampleFormat::U8 => all::<u8>(data),
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn of_very_many_channels_the_first_two_are_heard() {
        let values: Vec<f32> = (0..36).map(|value| value as f32).collect();
        let heard: Vec<_> = first_channels(&values, 18, 2).collect();
        assert_eq!(heard, [0., 1., 18., 19.]);
    }

    #[test]
    fn the_end_comes_in_every_case() {
        type End = Box<dyn FnOnce(Option<Failure>) + Send>;
        let ended = |action: fn(Ending<End>)| {
            let (sender, ended) = mpsc::channel();
            let end = move |failure| sender.send(failure).unwrap();
            let ending = Ending::new(Box::new(end) as End);
            let _ = thread::spawn(move || action(ending)).join();
            ended.recv().unwrap()
        };
        // Such as in a thread that never starts.
        assert_eq!(ended(drop), Some(Failure::Busy));
        assert_eq!(ended(|_ending| panic!("on purpose")), Some(Failure::Busy));
        assert_eq!(
            ended(|mut ending| ending.fail(Failure::Missing)),
            Some(Failure::Missing)
        );
        let late = |mut ending: Ending<_>| {
            ending.is_fine();
            ending.fail(Failure::Missing);
        };
        assert_eq!(ended(late), None);
    }

    #[test]
    fn many_changes_of_the_device_open_it_once() {
        let (sender, changes) = mpsc::channel();
        for _ in 0..3 {
            sender.send(Change::Device).unwrap();
        }
        assert!(rest(&changes));
        assert!(changes.try_recv().is_err());
        sender.send(Change::Device).unwrap();
        drop(Listening(sender));
        assert!(!rest(&changes));
    }
}
