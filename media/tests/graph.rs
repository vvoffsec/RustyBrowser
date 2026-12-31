//! Sound that pages make themselves, without a page.

use std::thread;
use std::time::{Duration, Instant};

use rustybrowser_media::demux::Stop;
use rustybrowser_media::graph::{Wire, decode};
use rustybrowser_media::voice::Voice;
use servo_media::audio::AudioStreamReader;

/// Each channel is louder than the one before.
fn wave(channels: u16, rate: u32, frames: u32) -> Vec<u8> {
    let size = u32::from(channels) * 2;
    let mut file = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0".to_vec();
    file.extend(channels.to_le_bytes());
    file.extend(rate.to_le_bytes());
    file.extend((rate * size).to_le_bytes());
    file.extend((size as u16).to_le_bytes());
    file.extend(b"\x10\0data");
    file.extend((frames * size).to_le_bytes());
    for frame in 0..frames {
        let value = (f64::from(frame) * 440. * std::f64::consts::TAU / f64::from(rate)).sin();
        for channel in 1..=channels {
            let loud = f64::from(channel) / f64::from(channels) * 32_000.;
            file.extend(((value * loud) as i16).to_le_bytes());
        }
    }
    let size = file.len() as u32 - 8;
    file[4..8].copy_from_slice(&size.to_le_bytes());
    file
}

fn loudness(samples: &[f32]) -> f32 {
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

/// How often a tone goes up through the middle in a second.
fn pitch(samples: &[f32], rate: f32) -> f32 {
    let ups = samples
        .windows(2)
        .filter(|pair| pair[0] < 0. && pair[1] >= 0.)
        .count();
    ups as f32 * rate / samples.len() as f32
}

#[test]
fn channels_stay_apart_at_any_rate() {
    for channels in [1, 2, 3, 6, 8] {
        for (from, to) in [
            (48_000, 48_000),
            (44_100, 48_000),
            (8_000, 96_000),
            (96_000, 22_050),
        ] {
            let decoded = decode(wave(channels, from, from), to).unwrap();
            assert_eq!(decoded.len(), usize::from(channels));
            for (index, samples) in decoded.iter().enumerate() {
                assert_eq!(
                    samples.len(),
                    to as usize,
                    "{channels} channels, {from} to {to}"
                );
                let expected = (index + 1) as f32 / f32::from(channels) * 0.69;
                assert!((loudness(samples) - expected).abs() < 0.01);
                assert!((pitch(samples, to as f32) - 440.).abs() < 2.);
            }
        }
    }
}

/// Otherwise there would be a gap each time that music starts again.
#[test]
fn nothing_is_added_to_the_ends() {
    let mut files = vec![
        include_bytes!("sound.ogg").to_vec(),
        include_bytes!("sound.mp3").to_vec(),
    ];
    // The others need the decoder process for it.
    if cfg!(target_os = "linux") {
        files.push(include_bytes!("sound.m4a").to_vec());
    }
    for file in files {
        let decoded = decode(file, 48_000).unwrap();
        assert_eq!(decoded.len(), 1);
        assert!(
            decoded[0].len().abs_diff(24_000) <= 1,
            "{} samples",
            decoded[0].len()
        );
        assert!((pitch(&decoded[0], 48_000.) - 440.).abs() < 4.);
        assert!(loudness(&decoded[0][..480]) > 0.05);
        assert!(loudness(&decoded[0][23_520..]) > 0.05);
    }
}

#[test]
fn broken_files_do_no_harm() {
    let file = wave(2, 48_000, 4800);
    for size in 0..60 {
        // An empty sound isn't one either.
        assert!(matches!(
            decode(file[..size.min(44)].to_vec(), 48_000),
            Err(Stop::Broken(_) | Stop::TooShort)
        ));
    }
    assert_eq!(decode(file[..2444].to_vec(), 48_000).unwrap()[0].len(), 600);
    for file in [
        &include_bytes!("sound.ogg")[..],
        include_bytes!("sound.mp3"),
        include_bytes!("sound.m4a"),
        &file[..500],
    ] {
        for at in (0..file.len()).step_by(31) {
            let mut broken = file.to_vec();
            broken[at] ^= 0xFF;
            let _ = decode(broken, 48_000);
        }
    }
}

fn pull(wire: &Wire) -> f32 {
    let block = wire.pull();
    if block.is_empty() {
        0.
    } else {
        block.data_chan_frame(0, 1)
    }
}

fn playing(count: usize) -> Wire {
    let wire = Wire::new(48_000.);
    wire.set_secret(false);
    let wire = wire.take_over();
    wire.push(vec![[0.25, 0.5]; count]);
    wire.play(true);
    wire
}

#[test]
fn a_wire_carries_what_the_page_may_know() {
    let wire = playing(4800);
    assert_eq!(pull(&wire), 0.5);
    wire.set_volume(0.5);
    assert_eq!(pull(&wire), 0.25);
    wire.play(false);
    assert_eq!(pull(&wire), 0.);
    assert_eq!(wire.taken(), 2 * 128);
    wire.play(true);
    wire.set_secret(true);
    assert_eq!(pull(&wire), 0.);
    assert_eq!(wire.taken(), 3 * 128);
    // What waits belongs to the secret file.
    wire.set_secret(false);
    assert_eq!(pull(&wire), 0.);
}

/// `ended` depends on it.
#[test]
fn a_wire_reaches_its_end() {
    let wire = playing(200);
    for _ in 0..4 {
        pull(&wire);
    }
    assert_eq!(wire.played(), 200);
}

#[test]
fn a_wire_goes_on_without_a_context() {
    let wire = playing(48_000);
    let start = Instant::now();
    pull(&wire);
    thread::sleep(Duration::from_millis(100));
    let played = wire.played();
    // A busy computer can take longer.
    if start.elapsed() < Duration::from_millis(200) {
        assert_eq!(played, 128);
    }
    thread::sleep(Duration::from_millis(200));
    assert!(wire.played() > 10_000);
}
