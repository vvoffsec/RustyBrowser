//! Recordings of live tracks, read by the same code that plays files.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use rustybrowser_media::demux::{Demuxer, Event, Packet, Pieces, SECOND, Time, Track as FileTrack};
use rustybrowser_media::live::{Frame, Source, Track};
use rustybrowser_media::pictures::{self, Picture, Show};
use rustybrowser_media::recorder::{Part, Rates, Recording, can_make};
use rustybrowser_media::sound;
use rustybrowser_media::webm::Webm;
use servo_media::streams::MediaStreamType::{Audio, Video};

const PATIENCE: Duration = Duration::from_secs(20);

fn record(tracks: &[&Arc<Track>], slice: Option<Duration>) -> (Recording, Receiver<Part>) {
    let (sender, parts) = mpsc::channel();
    let tracks: Vec<_> = tracks.iter().map(|track| Arc::clone(track)).collect();
    let give = move |part: Option<Part>| part.is_none_or(|part| sender.send(part).is_ok());
    let recording = Recording::start(tracks, Rates::new(None, None), slice, give);
    (recording.unwrap(), parts)
}

/// The size, the first pixel and the time of each picture.
struct Seen(Vec<(u32, u32, [u8; 4], Time)>);

impl Show for Seen {
    fn wants(&mut self, _: Time) -> bool {
        true
    }

    fn show(&mut self, it: Picture) {
        let pixel = *it.pixels.first_chunk().unwrap();
        self.0.push((it.width, it.height, pixel, it.time));
    }
}

fn read(file: &[u8]) -> (Vec<FileTrack>, Vec<Packet>) {
    let mut pieces = Pieces::default();
    pieces.push(file);
    pieces.is_complete = true;
    let (mut webm, mut tracks, mut packets) = (Webm::new(), vec![], vec![]);
    loop {
        match webm.next(&mut pieces).unwrap() {
            Event::Header(header) => tracks = header.tracks,
            Event::Packet(packet) => packets.push(packet),
            Event::End => return (tracks, packets),
            Event::Unknown => panic!("a part of it has no meaning"),
            _ => {}
        }
    }
}

fn tone(seconds: f32) -> Vec<[f32; 2]> {
    let sample = |at| (at as f32 / 48_000. * 440. * std::f32::consts::TAU).sin() / 2.;
    (0..(seconds * 48_000.) as u32)
        .map(|at| [sample(at), 0.])
        .collect()
}

fn plain(width: u32, height: u32, color: [u8; 4]) -> Frame {
    let pixels = Arc::new(color.repeat((width * height) as usize));
    Frame {
        width,
        height,
        pixels,
    }
}

#[test]
fn a_recording_has_the_sound_and_the_pictures() {
    let (sounds, colors) = (Source::new(Audio), Source::new(Video));
    let (ear, eye) = (Track::new(&sounds), Track::new(&colors));
    let (recording, parts) = record(&[&ear, &eye], None);
    let sound = tone(1.);
    sounds.push_sound(&sound);
    // An odd size, and another one later.
    colors.push_picture(&plain(35, 21, [0, 0, 255, 255]));
    thread::sleep(Duration::from_millis(300));
    colors.push_picture(&plain(64, 48, [255, 0, 0, 255]));
    thread::sleep(Duration::from_millis(100));
    drop(recording);
    let part = parts.recv_timeout(PATIENCE).unwrap();
    assert!(part.is_last && !part.is_broken && part.start.is_zero());

    let (tracks, packets) = read(&part.data);
    let [ear, eye] = &tracks[..] else {
        panic!("{tracks:?}");
    };
    assert_eq!((eye.width, eye.height), (35, 21));
    let mut decoder = pictures::decoder(eye).unwrap();
    let mut seen = Seen(vec![]);
    for packet in packets.iter().filter(|packet| packet.track == eye.id) {
        assert!(packet.is_key);
        assert!(decoder.decode(packet, &mut seen).is_ok());
    }
    let [first, second] = seen.0[..] else {
        panic!("{:?}", seen.0);
    };
    assert_eq!((first.0, first.1, second.0, second.1), (35, 21, 64, 48));
    let is_like =
        |is: [u8; 4], wanted: [u8; 4]| is.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) < 8);
    assert!(
        is_like(first.2, [0, 0, 255, 255]) && is_like(second.2, [255, 0, 0, 255]),
        "{:?}",
        seen.0
    );
    let between = second.3 - first.3;
    assert!((SECOND / 4..SECOND).contains(&between), "{between}");

    let mut decoder = sound::Decoder::new(ear).unwrap();
    let early = decoder.early();
    let mut heard = vec![];
    for (index, packet) in packets.iter().filter(|it| it.track == ear.id).enumerate() {
        assert_eq!(packet.time, index as i64 * SECOND / 50);
        heard.extend(decoder.decode(&packet.data).unwrap().values);
    }
    let heard = &heard.as_chunks::<2>().0[early..];
    assert!(heard.len() >= sound.len());
    // Both are at the same place in the tone, and the sides aren't swapped.
    let error: f32 = heard
        .iter()
        .zip(&sound)
        .map(|(a, b)| (a[0] - b[0]).abs())
        .sum();
    assert!(error / (sound.len() as f32) < 0.05, "{error}");
    assert!(heard.iter().all(|[_, right]| right.abs() < 0.1));
}

#[test]
fn pauses_and_gaps_keep_their_place() {
    let source = Source::new(Audio);
    let track = Track::new(&source);
    let (recording, parts) = record(&[&track], None);
    source.push_sound(&tone(0.1));
    recording.pause();
    source.push_sound(&tone(0.1));
    thread::sleep(Duration::from_millis(700));
    recording.resume();
    source.push_sound(&tone(0.1));
    recording.ask_for_part();
    let first = parts.recv_timeout(PATIENCE).unwrap();
    assert!(!first.is_last);
    // Nothing comes for a while, such as from a graph that stands still.
    thread::sleep(Duration::from_millis(900));
    source.push_sound(&tone(0.1));
    // It ends by itself with the track.
    source.end();
    let last = parts.recv_timeout(PATIENCE).unwrap();
    assert!(last.is_last && last.start > first.start);
    let (_, packets) = read(&[first.data, last.data].concat());
    let times: Vec<_> = packets.iter().map(|it| it.time * 1000 / SECOND).collect();
    let (before, after) = times.split_at(10);
    let wanted: Vec<_> = (0..10).map(|index| times[0] + index * 20).collect();
    let is_right = before.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) < 2);
    assert!(is_right, "{times:?}");
    assert!((700..2000).contains(&after[0]), "{times:?}");
    assert!((5..=6).contains(&after.len()), "{times:?}");
}

/// Each piece of sound began before the pictures that came while it was heard.
#[test]
fn times_never_go_back() {
    let (sounds, colors) = (Source::new(Audio), Source::new(Video));
    let (ear, eye) = (Track::new(&sounds), Track::new(&colors));
    let (recording, parts) = record(&[&ear, &eye], Some(Duration::from_millis(100)));
    for index in 0..30 {
        thread::sleep(Duration::from_millis(50));
        colors.push_picture(&plain(32, 32, [index * 8, 0, 0, 255]));
        if index % 6 == 5 {
            sounds.push_sound(&tone(0.3));
        }
    }
    drop(recording);
    let file: Vec<u8> = parts.iter().flat_map(|part| part.data).collect();
    let (_, packets) = read(&file);
    let times: Vec<_> = (packets.iter())
        .map(|it| (it.time * 1000 / SECOND, it.track))
        .collect();
    assert!(times.is_sorted_by_key(|(time, _)| *time), "{times:?}");
    let sound = (times.iter()).filter(|(_, track)| *track == times[0].1);
    assert!(times.len() > 75 && sound.count() > 15, "{times:?}");
}

#[test]
fn sound_that_begins_late_stays_late() {
    let source = Source::new(Audio);
    let track = Track::new(&source);
    let (recording, parts) = record(&[&track], None);
    // Shorter than what counts as a gap later.
    thread::sleep(Duration::from_millis(350));
    source.push_sound(&tone(0.1));
    drop(recording);
    let (_, packets) = read(&parts.recv_timeout(PATIENCE).unwrap().data);
    let begin = packets[0].time * 1000 / SECOND;
    assert!((200..2000).contains(&begin), "{begin}");
}

#[test]
fn parts_come_by_themselves_if_the_page_wants_that() {
    let source = Source::new(Audio);
    let track = Track::new(&source);
    let (recording, parts) = record(&[&track], Some(Duration::from_millis(50)));
    let mut file = vec![];
    for _ in 0..3 {
        source.push_sound(&tone(0.1));
        thread::sleep(Duration::from_millis(60));
        source.push_sound(&tone(0.1));
        file.extend(parts.recv_timeout(PATIENCE).unwrap().data);
    }
    drop(recording);
    while let Ok(part) = parts.recv_timeout(PATIENCE) {
        file.extend(part.data);
    }
    let (_, packets) = read(&file);
    assert_eq!(packets.len(), 31);

    // Nobody wants this one.
    let (sender, asked) = mpsc::channel();
    let give = move |_| sender.send(()).is_err();
    let rates = Rates::new(None, None);
    let _recording = Recording::start([track.clone()], rates, None, give).unwrap();
    source.push_sound(&tone(0.1));
    assert!(asked.recv_timeout(PATIENCE).is_ok());
    assert!(asked.recv_timeout(PATIENCE).is_err(), "it goes on");
}

#[test]
fn only_what_can_be_made_is_offered() {
    for kind in [
        "",
        "audio/webm",
        "Audio/WebM;codecs=opus",
        "video/webm; codecs=\"vp8, opus\"",
        "video/webm;codecs=vp8",
    ] {
        assert!(can_make(kind), "{kind}");
    }
    for kind in [
        "audio/mp4",
        "audio/ogg;codecs=opus",
        "audio/webm;codecs=vp8",
        "video/webm;codecs=vp9",
        "video/webm;codecs=vp8,mp4a.40.2",
        "webm",
    ] {
        assert!(!can_make(kind), "{kind}");
    }
}
