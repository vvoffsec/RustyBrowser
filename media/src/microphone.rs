//! Listens with the microphone, in the browser process.

use std::mem;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Data, ErrorKind, InputCallbackInfo, SampleFormat, Stream};
use log::warn;

use crate::sound::{Converter, Samples};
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

/// Dropping it turns the microphone off, also if nobody takes the samples.
pub struct Listening(Sender<()>);

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Turns it on. `take` gets everything and says whether it wants more. It may wait. `end` runs once the
/// microphone is off again, and hears why if it never was on.
pub fn listen(
    mut take: impl FnMut(Heard) -> bool + Send + 'static,
    end: impl FnOnce(Option<Failure>) + Send + 'static,
) -> Listening {
    let (stop, stops) = mpsc::channel();
    let for_stream = stop.clone();
    let run = move || {
        let (pieces, arriving) = mpsc::sync_channel::<Samples>(MOST_WAITING);
        // It has to stay on this thread.
        let stream = match open(pieces, for_stream.clone()) {
            Ok(stream) => stream,
            Err(error) => {
                warn!("The microphone can't be used: {error}");
                return end(Some(match error.kind() {
                    ErrorKind::DeviceNotAvailable | ErrorKind::HostUnavailable => Failure::Missing,
                    _ => Failure::Busy,
                }));
            }
        };
        let taker = move || {
            let mut converter = Converter::new(RATE);
            let mut wants_more = take(Heard::Started);
            while wants_more && let Ok(samples) = arriving.recv() {
                let sound = converter.convert(&samples);
                let middle = sound.iter().map(|[left, right]| (left + right) / 2.);
                wants_more = take(Heard::Samples(middle.collect()));
            }
            let _ = for_stream.send(());
        };
        if thread::Builder::new().spawn(taker).is_ok() {
            let _ = stops.recv();
        }
        drop(stream);
        end(None);
    };
    if let Err(error) = thread::Builder::new()
        .name("Microphone".to_owned())
        .spawn(run)
    {
        warn!("The microphone can't be used: {error}");
    }
    Listening(stop)
}

fn open(pieces: SyncSender<Samples>, stop: Sender<()>) -> Result<Stream, cpal::Error> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or_else(|| cpal::Error::from(ErrorKind::DeviceNotAvailable))?;
    // Otherwise it would only hear silence.
    #[cfg(target_os = "macos")]
    if !crate::camera::macos::may_hear() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    // Not every system converts what comes in.
    let usual = device.default_input_config()?;
    let (format, config) = (usual.sample_format(), usual.config());
    let (channels, rate) = (usize::from(config.channels), config.sample_rate);
    // Some devices hand out very few at once.
    let enough = rate as usize / 100 * channels;
    let mut gathered = vec![];
    let stream = device.build_input_stream_raw(
        config,
        format,
        move |data: &Data, _: &InputCallbackInfo| {
            gathered.append(&mut values(data));
            if gathered.len() < enough {
                return;
            }
            let samples = Samples {
                values: mem::take(&mut gathered),
                channels,
                rate,
            };
            if samples.is_valid() {
                // This thread mustn't wait.
                let _ = pieces.try_send(samples);
            }
        },
        move |error| match error.kind() {
            ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => {}
            _ => {
                let _ = stop.send(());
            }
        },
        None,
    )?;
    stream.play()?;
    Ok(stream)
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
