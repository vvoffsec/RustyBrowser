//! What a page can do with its `MediaSource`, without a page.

use std::thread;
use std::time::{Duration, Instant};

use rustybrowser_media::buffers::{Buffers, support};
use rustybrowser_media::demux::{Demuxer, Event, Packet, Pieces, SECOND, Stop, from_seconds};
use servo_media::SupportsMediaType;

fn element(id: &[u8], content: &[u8]) -> Vec<u8> {
    let size = (content.len() as u64 | 1 << 56).to_be_bytes();
    [id, &size, content].concat()
}

const VIDEO: u8 = 1;
const SOUND: u8 = 2;

fn header(tracks: &[u8], width: u16) -> Vec<u8> {
    let entry = |&number: &u8| {
        let kind = if number == VIDEO {
            [
                element(&[0x86], b"V_VP9"),
                element(&[0xE0], &element(&[0xB0], &width.to_be_bytes())),
            ]
        } else {
            [element(&[0x86], b"A_OPUS"), element(&[0xE1], &[])]
        };
        element(
            &[0xAE],
            &[element(&[0xD7], &[number]), kind.concat()].concat(),
        )
    };
    let tracks = element(
        &[0x16, 0x54, 0xAE, 0x6B],
        &tracks.iter().flat_map(entry).collect::<Vec<_>>(),
    );
    [
        element(&[0x1A, 0x45, 0xDF, 0xA3], &[]),
        vec![0x18, 0x53, 0x80, 0x67, 0xFF],
        tracks,
    ]
    .concat()
}

/// Blocks of 100 ms from a time in ms. The first one is a key picture, and all have this content.
fn cluster(track: u8, start: u64, count: u8, content: &[u8]) -> Vec<u8> {
    let mut data = element(&[0xE7], &start.to_be_bytes());
    for index in 0..count {
        let [high, low] = (i16::from(index) * 100).to_be_bytes();
        let flags = if index == 0 || track == SOUND {
            0x80
        } else {
            0
        };
        data.extend(element(
            &[0xA3],
            &[&[0x80 | track, high, low, flags], content].concat(),
        ));
    }
    element(&[0x1F, 0x43, 0xB6, 0x75], &data)
}

fn video() -> (Buffers, u32) {
    let buffers = Buffers::default();
    let id = buffers.add_source("video/webm; codecs=\"vp9\"").unwrap();
    buffers.append(id, &header(&[VIDEO], 320)).unwrap();
    (buffers, id)
}

fn next(buffers: &mut Buffers) -> Result<Event, Stop> {
    buffers.next(&mut Pieces::default())
}

/// Everything that is there, without waiting for more.
fn read(buffers: &mut Buffers) -> Vec<Packet> {
    buffers.take_header();
    let stop = buffers.clone();
    let stopper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        stop.interrupt();
    });
    let mut packets = vec![];
    loop {
        match next(buffers) {
            Ok(Event::Packet(packet)) => packets.push(packet),
            Ok(Event::End) | Err(_) => break,
            Ok(_) => {}
        }
    }
    stopper.join().unwrap();
    buffers.go_on();
    packets
}

fn times(packets: &[Packet]) -> Vec<i64> {
    packets
        .iter()
        .map(|packet| packet.time / (SECOND / 1000))
        .collect()
}

/// Rounded, because the last block is only guessed to be as long as the one before.
fn spans(spans: &[std::ops::Range<f64>]) -> Vec<(i64, i64)> {
    let round = |time: f64| (time * 10.).round() as i64;
    spans
        .iter()
        .map(|span| (round(span.start), round(span.end)))
        .collect()
}

#[test]
fn says_what_it_supports() {
    let answer = |kind| match support(kind) {
        SupportsMediaType::Probably => "yes",
        SupportsMediaType::Maybe => "maybe",
        SupportsMediaType::No => "no",
    };
    assert_eq!(answer("video/webm; codecs=\"vp9, opus\""), "yes");
    assert_eq!(answer("VIDEO/MP4;codecs=\"av01.0.04M.08\""), "yes");
    assert_eq!(answer("video/webm"), "maybe");
    assert_eq!(answer("audio/aac"), "yes");
    assert_eq!(answer("video/webm;codecs=\"avc1.42E01E\""), "no");
    // Ten bits.
    assert_eq!(answer("video/mp4;codecs=\"avc1.6E0028\""), "no");
    for kind in [
        "",
        "video/webm;codecs=\",\"",
        "audio/mpeg;codecs=mp3",
        "audio/wav;codecs=1",
        "text/webm;codecs=vp9",
    ] {
        assert_eq!(answer(kind), "no", "{kind}");
    }

    let h264 = "video/mp4;codecs=\"avc1.42E01E\"";
    assert_eq!(answer(h264), "yes");
    #[cfg(target_os = "linux")]
    {
        rustybrowser_media::openh264::switch(false);
        assert_eq!(answer(h264), "no");
        assert!(rustybrowser_media::openh264::library().is_err());
        rustybrowser_media::openh264::switch(true);
    }
}

#[test]
fn small_pieces_give_the_same() {
    let data = [
        header(&[VIDEO], 320),
        cluster(VIDEO, 0, 10, b"a"),
        cluster(VIDEO, 1000, 10, b"b"),
    ];
    let data = data.concat();
    let read_with = |size: usize| {
        let mut buffers = Buffers::default();
        let id = buffers.add_source("video/webm").unwrap();
        data.chunks(size)
            .for_each(|piece| buffers.append(id, piece).unwrap());
        assert_eq!(buffers.take_header().unwrap().tracks.len(), 1);
        assert_eq!(spans(&buffers.buffered()), [(0, 20)]);
        read(&mut buffers)
    };
    let whole = read_with(usize::MAX);
    assert_eq!(
        times(&whole),
        (0..20).map(|index| index * 100).collect::<Vec<_>>()
    );
    for size in [1, 7, 100] {
        assert_eq!(read_with(size), whole);
    }
}

#[test]
fn gaps_are_waited_for() {
    let (mut buffers, id) = video();
    // One of 50 ms, and one of a second.
    for start in [0, 1050, 3050] {
        buffers
            .append(id, &cluster(VIDEO, start, 10, b"a"))
            .unwrap();
    }
    assert_eq!(spans(&buffers.buffered()), [(0, 21), (31, 41)]);
    assert_eq!(read(&mut buffers).len(), 20);
    assert_eq!(buffers.ahead(2.5), None);
    assert!(buffers.ahead(0.5).unwrap() > 1.5);
    buffers.append(id, &cluster(VIDEO, 2050, 10, b"a")).unwrap();
    assert_eq!(times(&read(&mut buffers))[..2], [2050, 2150]);

    // Many videos start somewhat later than zero.
    let (buffers, id) = video();
    buffers.append(id, &cluster(VIDEO, 112, 10, b"a")).unwrap();
    assert!(buffers.ahead(0.).is_some());
}

#[test]
fn a_jump_waits_and_starts_at_a_key() {
    let (mut buffers, id) = video();
    buffers.append(id, &cluster(VIDEO, 0, 10, b"a")).unwrap();
    buffers.seek(5 * SECOND, &mut Pieces::default()).unwrap();
    assert!(read(&mut buffers).is_empty());
    buffers.append(id, &cluster(VIDEO, 4500, 10, b"a")).unwrap();
    assert_eq!(times(&read(&mut buffers))[..2], [4500, 4600]);
}

/// The player goes on with what it was reading until the new pictures have a key.
#[test]
fn a_replaced_part_is_read_from_its_next_key() {
    let (mut buffers, id) = video();
    buffers.take_header().unwrap();
    buffers.append(id, &cluster(VIDEO, 0, 30, b"old")).unwrap();
    assert_eq!(
        next(&mut buffers).map(|event| matches!(event, Event::Header(_))),
        Ok(true)
    );
    for _ in 0..12 {
        assert!(matches!(next(&mut buffers), Ok(Event::Packet(_))));
    }
    buffers.append(id, &header(&[VIDEO], 640)).unwrap();
    buffers
        .append(id, &cluster(VIDEO, 1000, 10, b"new"))
        .unwrap();
    buffers
        .append(id, &cluster(VIDEO, 2000, 10, b"new"))
        .unwrap();
    let packets = read(&mut buffers);
    assert_eq!(
        times(&packets),
        (12..30).map(|index| index * 100).collect::<Vec<_>>()
    );
    let (old, new) = packets.split_at(8);
    assert!(old.iter().all(|packet| packet.data == b"old"));
    assert!(new.iter().all(|packet| packet.data == b"new"));
    let width = |packet: &Packet| packet.setup.as_ref().unwrap().width;
    assert_eq!((width(&old[0]), width(&new[0])), (320, 640));
    assert_eq!(spans(&buffers.buffered()), [(0, 30)]);
}

#[test]
fn removing_takes_what_depends_on_it() {
    let (buffers, id) = video();
    buffers.append(id, &cluster(VIDEO, 0, 10, b"a")).unwrap();
    buffers.append(id, &cluster(VIDEO, 1000, 10, b"a")).unwrap();
    buffers.remove(id, 0.5..0.6);
    assert_eq!(spans(&buffers.buffered()), [(0, 5), (10, 20)]);
    // Until the end.
    buffers.remove(id, 1.5..f64::INFINITY);
    assert_eq!(spans(&buffers.buffered()), [(0, 5), (10, 15)]);
    buffers.remove(id, 0. ..100.);
    assert_eq!((buffers.buffered().len(), buffers.kept()), (0, 0));
}

#[test]
fn a_shorter_track_only_counts_until_the_end() {
    let mut buffers = Buffers::default();
    let video = buffers.add_source("video/webm").unwrap();
    let sound = buffers.add_source("audio/webm").unwrap();
    buffers.append(video, &header(&[VIDEO], 320)).unwrap();
    assert!(
        buffers.take_header().is_none(),
        "the other one has no header yet"
    );
    buffers.append(sound, &header(&[SOUND], 0)).unwrap();
    assert_eq!(buffers.take_header().unwrap().tracks.len(), 2);
    assert!(buffers.add_source("video/webm").is_none());
    buffers
        .append(video, &cluster(VIDEO, 0, 100, b"a"))
        .unwrap();
    assert_eq!(spans(&buffers.buffered()), []);
    // The other track isn't read far ahead.
    let packets = read(&mut buffers);
    assert!(
        packets.len() > 30 && packets.len() < 50,
        "{}",
        packets.len()
    );
    buffers.append(sound, &cluster(SOUND, 0, 50, b"b")).unwrap();
    assert_eq!(spans(&buffers.buffered()), [(0, 50)]);
    buffers.set_ended(true);
    assert_eq!(spans(&buffers.buffered()), [(0, 100)]);
    assert_eq!(packets.len() + read(&mut buffers).len(), 150);
    // The page adds something after the end.
    buffers.set_ended(false);
    assert_eq!(next(&mut buffers), Ok(Event::More));
    buffers
        .append(video, &cluster(VIDEO, 10_000, 10, b"a"))
        .unwrap();
    buffers
        .append(sound, &cluster(SOUND, 5000, 60, b"a"))
        .unwrap();
    assert_eq!(read(&mut buffers).len(), 70);
    buffers.remove_source(sound);
    assert!(matches!(next(&mut buffers), Ok(Event::Gone(_))));
}

#[test]
fn a_sequence_ignores_times() {
    let (buffers, id) = video();
    buffers.set_sequence(id, true);
    buffers.append(id, &cluster(VIDEO, 5000, 10, b"a")).unwrap();
    assert_eq!(buffers.settings(id).offset, -5.);
    buffers.append(id, &cluster(VIDEO, 1000, 10, b"a")).unwrap();
    assert_eq!(spans(&buffers.buffered()), [(0, 20)]);
}

#[test]
fn an_offset_and_a_window_apply() {
    let (buffers, id) = video();
    buffers.set_offset(id, 10.);
    buffers.set_window(id, 10.5..12.5);
    for start in [0, 1000, 2000] {
        buffers
            .append(id, &cluster(VIDEO, start, 10, b"a"))
            .unwrap();
    }
    // The first cluster has no key inside of the window.
    let buffered = buffers.buffered();
    assert_eq!((buffered.len(), buffered[0].start), (1, 11.));
    assert!((buffered[0].end - 12.5).abs() < 0.001, "{buffered:?}");
}

#[test]
fn a_segment_can_be_given_up() {
    let (buffers, id) = video();
    let data = cluster(VIDEO, 0, 10, b"a");
    buffers.append(id, &data[..data.len() / 2]).unwrap();
    assert!(buffers.is_in_segment(id));
    buffers.restart(id);
    assert!(!buffers.is_in_segment(id));
    buffers.append(id, &cluster(VIDEO, 2000, 10, b"a")).unwrap();
    assert_eq!(spans(&buffers.buffered())[1..], [(20, 30)]);
}

#[test]
fn room_is_made_around_the_position() {
    let (buffers, id) = video();
    let content = vec![0; 1 << 20];
    for start in 0..14 {
        assert!(buffers.make_room(id, 5.5, 10 << 20));
        buffers
            .append(id, &cluster(VIDEO, start * 1000, 10, &content))
            .unwrap();
    }
    assert!(buffers.make_room(id, 5.5, 39 << 20));
    assert_eq!(spans(&buffers.buffered()), [(30, 140)]);
    assert!(!buffers.make_room(id, 5.5, 80 << 20));
    assert!(!buffers.make_room(id, 100., 200 << 20));
}

#[test]
fn wrong_data_is_an_error() {
    let buffers = Buffers::default();
    let id = buffers.add_source("video/webm").unwrap();
    assert!(
        buffers.append(id, &cluster(VIDEO, 0, 1, b"a")).is_err(),
        "no header"
    );
    let (buffers, id) = video();
    assert!(
        buffers.append(id, &header(&[SOUND], 0)).is_err(),
        "another codec"
    );
    let (buffers, id) = video();
    buffers.change_kind(id, "video/webm");
    assert!(
        buffers.append(id, &cluster(VIDEO, 0, 1, b"a")).is_err(),
        "still the old header"
    );
    assert!(buffers.append(id, &[0; 100]).is_err());
    let elsewhere = Buffers::default();
    assert!(elsewhere.append(id, b"").is_err());
}

/// Changes random bytes. Nothing may panic, and little data may not take much memory.
#[test]
fn odd_data_does_no_harm() {
    let data = [
        header(&[VIDEO, SOUND], 320),
        cluster(VIDEO, 0, 10, b"abc"),
        cluster(SOUND, 0, 10, b"abc"),
        cluster(VIDEO, 700, 10, b"abc"),
    ];
    let data = data.concat();
    let mut random = 1_u32;
    let mut random = |below: usize| {
        random ^= random << 13;
        random ^= random >> 17;
        random ^= random << 5;
        random as usize % below
    };
    for _ in 0..3000 {
        let mut data = data.clone();
        for _ in 0..=random(4) {
            let at = random(data.len());
            data[at] = random(256) as u8;
        }
        let mut buffers = Buffers::default();
        let id = buffers.add_source("video/webm").unwrap();
        for piece in data.chunks(1 + random(data.len())) {
            if buffers.append(id, piece).is_err() {
                buffers.restart(id);
            }
            buffers.set_offset(id, [0., -1e300, 1e300, 0.5][random(4)]);
            buffers.set_sequence(id, random(2) == 0);
            buffers.remove(id, random(3) as f64..3.);
        }
        let _ = (
            buffers.buffered(),
            buffers.ahead(0.),
            buffers.last_times(),
            buffers.make_room(id, 1., 1 << 20),
        );
        assert!(buffers.kept() < 100_000);
        buffers.set_ended(true);
        if buffers.take_header().is_some() {
            while !matches!(next(&mut buffers), Ok(Event::End)) {
                assert!(buffers.kept() < 100_000);
                if buffers.buffered().len() > 1 || buffers.ahead(0.).is_none() {
                    break;
                }
            }
        }
    }
}

/// Four packets of MP3 with 128 kbit/s and 44.1 kHz, or of AAC with 48 kHz. They're silent.
fn bare(kind: &str) -> (Vec<u8>, i64) {
    if kind == "audio/mpeg" {
        let mut packet = vec![0xFF, 0xFB, 0x90, 0];
        packet.resize(417, 0);
        (packet.repeat(4), 1152 * SECOND / 44_100)
    } else {
        let packet = [0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x7F, 0xFC, 1, 2, 3, 4];
        (packet.repeat(4), 1024 * SECOND / 48_000)
    }
}

#[test]
fn sound_without_times_follows_itself() {
    for kind in ["audio/mpeg", "audio/aac"] {
        let (data, length) = bare(kind);
        let mut buffers = Buffers::default();
        let id = buffers.add_source(kind).unwrap();
        assert!(buffers.has_no_times(id) && buffers.settings(id).is_sequence);
        // Notes come first, and the pieces don't end where packets do.
        buffers.append(id, b"ID3\x04\0\0\0\0\0\x02ab").unwrap();
        for piece in data.chunks(5) {
            buffers.append(id, piece).unwrap();
        }
        buffers.restart(id);
        buffers.append(id, &data).unwrap();
        let packets = read(&mut buffers);
        assert_eq!(packets.len(), 8, "{kind}");
        for (packet, index) in packets.iter().zip(0..) {
            assert!(
                (packet.time - index * length).abs() < 1000,
                "{kind} {packet:?}"
            );
        }
        assert!(buffers.append(id, b"something else").is_err());
    }
}

/// A page can say that a live stream goes on forever.
#[test]
fn a_jump_to_any_time_does_no_harm() {
    let (mut buffers, id) = video();
    buffers.append(id, &cluster(VIDEO, 0, 10, b"a")).unwrap();
    buffers.take_header();
    for target in [f64::MAX, f64::INFINITY, -1e300, f64::NAN] {
        buffers
            .seek(from_seconds(target), &mut Pieces::default())
            .unwrap();
        read(&mut buffers);
    }
}

/// Recordings of a screen often have only one key at the start.
#[test]
fn many_pictures_after_one_key_are_added_quickly() {
    let (buffers, id) = video();
    let block = |index: u16| {
        let [high, low] = (index % 1000).to_be_bytes();
        let flags = if index == 0 { 0x80 } else { 0 };
        let block = element(&[0xA3], &[0x80 | VIDEO, high, low, flags, 1]);
        if index.is_multiple_of(1000) {
            let time = element(&[0xE7], &u64::from(index).to_be_bytes());
            [vec![0x1F, 0x43, 0xB6, 0x75, 0xFF], time, block].concat()
        } else {
            block
        }
    };
    let data: Vec<_> = (0..60_000).flat_map(block).collect();
    let start = Instant::now();
    buffers.append(id, &data).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(spans(&buffers.buffered()), [(0, 600)]);
}
