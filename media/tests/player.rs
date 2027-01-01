//! Files and the player, without a page.

use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use rustybrowser_media::demux::{
    Codec, Demuxer, Event, Input, Packet, Pieces, SECOND, Stop, Time, Track,
};
use rustybrowser_media::files;
use rustybrowser_media::graph::{Wire, decode};
use rustybrowser_media::live::{self, Frame, Source, Track as LiveTrack};
use rustybrowser_media::loading::{Loading, Need};
use rustybrowser_media::mp4::Mp4;
use rustybrowser_media::pictures::{self, Picture, Show};
use rustybrowser_media::player::Player;
use rustybrowser_media::webm::Webm;
use servo_base::generic_channel::GenericCallback;
use servo_media::ClientContextId;
use servo_media::audio::AudioStreamReader;
use servo_media::player::video::{VideoFrame, VideoFrameRenderer};
use servo_media::player::{Player as _, PlayerEvent};
use servo_media::streams::MediaStreamType;

const VIDEO: u8 = 1;
const SOUND: u8 = 2;
/// A red picture of 16 x 16 pixels, as VP8.
const PICTURE: [u8; 57] = [
    240, 2, 0, 157, 1, 42, 16, 0, 16, 0, 0, 71, 8, 133, 133, 136, 133, 132, 136, 2, 2, 2, 117, 170,
    3, 248, 3, 250, 2, 13, 77, 24, 0, 254, 253, 110, 243, 255, 227, 153, 55, 48, 196, 255, 142,
    109, 255, 241, 97, 60, 14, 40, 200, 255, 241, 81, 0,
];
/// 20 ms without a sound, as Opus.
const SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

fn element(id: &[u8], content: &[u8]) -> Vec<u8> {
    let size = (content.len() as u64 | 1 << 56).to_be_bytes();
    [id, &size, content].concat()
}

/// The start of a file with these tracks. The sound says that this many samples only prepare the
/// decoder.
fn webm(tracks: &[u8], early: u16) -> Vec<u8> {
    let head = [
        &b"OpusHead\x01\x01"[..],
        &early.to_le_bytes(),
        &[0x80, 0xBB, 0, 0, 0, 0, 0],
    ]
    .concat();
    let entry = |&number: &u8| {
        let kind = if number == VIDEO {
            element(&[0x86], b"V_VP8")
        } else {
            [element(&[0x86], b"A_OPUS"), element(&[0x63, 0xA2], &head)].concat()
        };
        element(&[0xAE], &[element(&[0xD7], &[number]), kind].concat())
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

fn block(track: u8, lacing: u8, content: &[u8]) -> Vec<u8> {
    element(
        &[0xA3],
        &[&[0x80 | track, 0, 0, 0x80 | lacing], content].concat(),
    )
}

/// Packets at these times in milliseconds, each in its own cluster.
fn packets(mut packets: Vec<(u64, u8)>) -> Vec<u8> {
    packets.sort_unstable();
    let cluster = |(time, track): (u64, u8)| {
        let content = if track == VIDEO {
            &PICTURE[..]
        } else {
            &SILENCE
        };
        let time = element(&[0xE7], &time.to_be_bytes());
        element(
            &[0x1F, 0x43, 0xB6, 0x75],
            &[time, block(track, 0, content)].concat(),
        )
    };
    packets.into_iter().flat_map(cluster).collect()
}

fn pictures(seconds: u64) -> impl Iterator<Item = (u64, u8)> {
    (0..seconds * 1000).step_by(200).map(|time| (time, VIDEO))
}

fn sound(seconds: std::ops::Range<u64>) -> impl Iterator<Item = (u64, u8)> {
    (seconds.start * 1000..seconds.end * 1000)
        .step_by(20)
        .map(|time| (time, SOUND))
}

fn boxed(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    [
        &(content.len() as u32 + 8).to_be_bytes(),
        &kind[..],
        content,
    ]
    .concat()
}

fn numbers(numbers: &[u32]) -> Vec<u8> {
    numbers
        .iter()
        .flat_map(|number| number.to_be_bytes())
        .collect()
}

/// The header of an MP4 file. Each track has this many samples of one byte.
fn movie(tracks: u32, samples: u32, is_fragmented: bool) -> Vec<u8> {
    let table = [
        boxed(
            b"stsd",
            &[numbers(&[0, 1]), boxed(b"vp09", &[0; 78])].concat(),
        ),
        boxed(b"stsz", &numbers(&[0, 1, samples])),
        boxed(b"stco", &numbers(&[0, 1, 8])),
        boxed(b"stsc", &numbers(&[0, 1, 1, samples, 1])),
    ];
    let media = [
        boxed(b"mdhd", &numbers(&[0, 0, 0, 1000, 0])),
        boxed(b"hdlr", &[&[0; 8], &b"vide"[..]].concat()),
        boxed(b"minf", &boxed(b"stbl", &table.concat())),
    ];
    let media = boxed(b"mdia", &media.concat());
    let track = |id| {
        boxed(
            b"trak",
            &[boxed(b"tkhd", &numbers(&[0, 0, 0, id])), media.clone()].concat(),
        )
    };
    let mut movie = boxed(b"mvhd", &numbers(&[0, 0, 0, 1000, 0]));
    movie.extend((1..=tracks).flat_map(track));
    if is_fragmented {
        movie.extend(boxed(b"mvex", &[]));
    }
    boxed(b"moov", &movie)
}

/// A second of video: ten pictures of one byte, the first of which may be a key.
fn fragment(second: u32, is_key: bool) -> Vec<u8> {
    let first = if is_key { 0 } else { 0x1_0000 };
    let run = |offset| {
        let track = [
            boxed(b"tfhd", &numbers(&[0x38, 1, 100, 1, 0x1_0000])),
            boxed(b"tfdt", &numbers(&[0, second * 1000])),
            boxed(b"trun", &numbers(&[0x0005, 10, offset, first])),
        ];
        boxed(b"moof", &boxed(b"traf", &track.concat()))
    };
    let offset = run(0).len() as u32 + 8;
    [run(offset), boxed(b"mdat", &[0; 10])].concat()
}

/// Everything up to the end, or to what's wrong.
fn read(demuxer: &mut dyn Demuxer, input: &mut dyn Input) -> (Vec<Packet>, Option<Stop>) {
    let mut packets = vec![];
    loop {
        match demuxer.next(input) {
            Ok(Event::Packet(packet)) => packets.push(packet),
            Ok(Event::End) => return (packets, None),
            Ok(_) => {}
            Err(stop) => return (packets, Some(stop)),
        }
    }
}

fn whole(data: &[u8]) -> Pieces {
    let mut pieces = Pieces::default();
    pieces.push(data);
    pieces.is_complete = true;
    pieces
}

struct Counter(Arc<Mutex<u32>>);

impl MallocSizeOf for Counter {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        0
    }
}

impl VideoFrameRenderer for Counter {
    fn render(&mut self, _: VideoFrame) {
        *self.0.lock().unwrap() += 1;
    }
}

fn player(wire: Option<Wire>) -> (Player, Receiver<PlayerEvent>, Arc<Mutex<u32>>) {
    let (sender, events) = mpsc::channel();
    let callback = GenericCallback::new(move |event: Result<PlayerEvent, _>| {
        let _ = sender.send(event.unwrap());
    });
    let count = Arc::new(Mutex::new(0));
    let renderer: Arc<Mutex<dyn VideoFrameRenderer>> = Arc::new(Mutex::new(Counter(count.clone())));
    let page = ClientContextId::build(1, 1);
    (
        Player::new(page, callback.unwrap(), Some(renderer), None, wire),
        events,
        count,
    )
}

/// Where the player is until it reaches this time or the end. In seconds.
fn positions(events: &Receiver<PlayerEvent>, until: f64) -> Vec<f64> {
    let start = Instant::now();
    let mut positions = vec![0.];
    while start.elapsed() < Duration::from_secs(6) && positions.last().is_some_and(|&at| at < until)
    {
        match events.recv_timeout(Duration::from_secs(1)) {
            Ok(PlayerEvent::PositionChanged(position)) => positions.push(position),
            Ok(PlayerEvent::EndOfStream) => break,
            Ok(PlayerEvent::Error(message)) => panic!("{message}"),
            _ => {}
        }
    }
    positions
}

/// Each header arrives in two halves at some point.
#[test]
fn a_file_that_arrives_slowly_is_read_to_its_end() {
    let webm = [
        webm(&[VIDEO, SOUND], 0),
        packets(pictures(2).chain(sound(0..1)).collect()),
    ]
    .concat();
    for file in [&webm[..], include_bytes!("macos-video.mp4")] {
        let loading = Loading::new(Box::new(|_| {}));
        let mut input = loading.clone();
        let reader = thread::spawn(move || {
            let mut demuxer = files::open(&mut input).unwrap();
            read(&mut *demuxer, &mut input)
        });
        for piece in file.chunks(3) {
            loading.push(piece.to_vec());
            thread::sleep(Duration::from_micros(20));
        }
        loading.end();
        let mut input = Loading::new(Box::new(|_| {}));
        input.push(file.to_vec());
        input.end();
        let mut demuxer = files::open(&mut input).unwrap();
        let expected = read(&mut *demuxer, &mut input);
        assert!(!expected.0.is_empty());
        assert_eq!(reader.join().unwrap(), expected);
    }
}

#[test]
fn pictures_go_on_after_a_short_sound() {
    let (player, events, count) = player(None);
    let file = packets(pictures(40).chain(sound(0..1)).collect());
    player
        .push_data([webm(&[VIDEO, SOUND], 0), file].concat())
        .unwrap();
    // More could follow.
    player.set_playback_rate(8.).unwrap();
    player.play().unwrap();
    assert!(positions(&events, 10.).last().is_some_and(|&at| at >= 10.));
    assert!(*count.lock().unwrap() > 20);
}

#[test]
fn a_hole_in_the_sound_is_silent() {
    for pictures in [None, Some(pictures(28))] {
        let has_pictures = pictures.is_some();
        let (player, events, _) = player(None);
        let file = pictures
            .into_iter()
            .flatten()
            .chain(sound(0..1))
            .chain(sound(26..28))
            .collect();
        let tracks = if has_pictures {
            &[VIDEO, SOUND][..]
        } else {
            &[SOUND]
        };
        player
            .push_data([webm(tracks, 0), packets(file)].concat())
            .unwrap();
        player.end_of_stream().unwrap();
        player.set_playback_rate(16.).unwrap();
        player.play().unwrap();
        let positions = positions(&events, f64::INFINITY);
        assert!(
            positions.last().is_some_and(|&at| (at - 28.).abs() < 0.1),
            "{positions:?}"
        );
        let step = positions
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .fold(0., f64::max);
        assert!(
            step < 4.,
            "jumped by {step} s with pictures: {has_pictures}"
        );
    }
}

/// The speakers only take two seconds at once, and would lose the rest.
#[test]
fn slow_silence_comes_bit_by_bit() {
    let wire = Wire::new(48_000.);
    let (player, _events, _) = player(Some(wire.clone()));
    let file = packets(vec![(0, SOUND), (3000, SOUND)]);
    player
        .push_data([webm(&[SOUND], 0), file].concat())
        .unwrap();
    player.end_of_stream().unwrap();
    player.set_playback_rate(1. / 16.).unwrap();
    player.play().unwrap();
    thread::sleep(Duration::from_secs(1));
    unsafe extern "C" fn nothing(_: *const c_void) -> usize {
        0
    }
    let mut ops = MallocSizeOfOps::new(nothing, None, None);
    let seconds = wire.size_of(&mut ops) / size_of::<[f32; 2]>() / 48_000;
    // It can have twice the room that it needs.
    assert!(seconds < 4, "{seconds} s");
}

/// Some live streams don't start at zero.
#[test]
fn a_late_start_isnt_waited_for() {
    for tracks in [&[SOUND][..], &[VIDEO, SOUND]] {
        let (player, events, _) = player(None);
        let file = pictures(1003)
            .chain(sound(1000..1003))
            .filter(|(time, _)| *time >= 1_000_000);
        let file = file.filter(|(_, track)| tracks.contains(track)).collect();
        player
            .push_data([webm(tracks, 0), packets(file)].concat())
            .unwrap();
        player.play().unwrap();
        let start = Instant::now();
        assert!(
            positions(&events, 1001.)
                .last()
                .is_some_and(|&at| at >= 1001.)
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}

/// Ten seconds of the same value.
fn wave(value: i16) -> Vec<u8> {
    let size = 48_000 * 2 * 10_u32;
    let mut file = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    file.extend(48_000_u32.to_le_bytes());
    file.extend(96_000_u32.to_le_bytes());
    file.extend(b"\x02\0\x10\0data");
    file.extend(size.to_le_bytes());
    file.extend(value.to_le_bytes().repeat(size as usize / 2));
    file[4..8].copy_from_slice(&(size + 36).to_le_bytes());
    file
}

/// Pulls as fast as a real context, for a tenth of a second. Returns the loudest sample.
fn pull(wire: &Wire) -> f32 {
    let mut loudest = 0_f32;
    for _ in 0..40 {
        let block = wire.pull();
        if !block.is_empty() {
            loudest = block
                .data_chan(0)
                .iter()
                .fold(loudest, |most, value| most.max(value.abs()));
        }
        thread::sleep(Duration::from_micros(2500));
    }
    loudest
}

/// An element keeps its wire when it plays another file.
#[test]
fn a_wire_only_carries_the_last_player() {
    let play = |wire: &Wire, value| {
        let (player, events, _) = player(Some(wire.clone()));
        player.push_data(wave(value)).unwrap();
        player.end_of_stream().unwrap();
        player.play().unwrap();
        (player, events)
    };
    for is_dropped in [true, false] {
        let wire = Wire::new(48_000.);
        let first = play(&wire, 20_000);
        for _ in 0..5 {
            assert_eq!(pull(&wire), 0., "the page may not know this file");
        }
        // The first one still pushes when the page chooses another file.
        wire.set_secret(false);
        assert_eq!(pull(&wire), 0.);
        let first = (!is_dropped).then_some(first);
        let (second, events) = play(&wire, 0);
        for _ in 0..3 {
            assert_eq!(pull(&wire), 0.);
        }
        drop(first);
        // It has its own count, and nobody else stops it.
        let position = positions(&events, 0.3)
            .into_iter()
            .find(|&at| at > 0.)
            .unwrap();
        assert!(position < 0.2, "starts at {position}");
        pull(&wire);
        assert!(!second.paused());
        let (_third, _) = play(&wire, 10_000);
        assert!((0..5).map(|_| pull(&wire)).fold(0., f32::max) > 0.25);
    }
}

#[test]
fn a_jump_in_fragments_starts_at_a_key() {
    let fragments = (0..8).flat_map(|second| fragment(second, second == 0 || second == 4));
    let file: Vec<_> = movie(1, 0, true).into_iter().chain(fragments).collect();
    let mut input = whole(&file);
    let mut mp4 = Mp4::new();
    assert_eq!(read(&mut mp4, &mut input).0.len(), 80);
    for (target, expected) in [(0, 0), (2, 0), (3, 0), (4, 4), (7, 4)] {
        mp4.seek(target * SECOND, &mut input).unwrap();
        let packets = read(&mut mp4, &mut input).0;
        assert_eq!(
            (packets[0].time, packets[0].is_key),
            (expected * SECOND, true)
        );
    }
}

/// The list at the start says at which parts decoding can start.
#[test]
fn an_index_of_fragments_only_leads_to_keys() {
    let fragments: Vec<_> = (0..8)
        .map(|second| fragment(second, second % 4 == 0))
        .collect();
    let mut index = numbers(&[0, 1, 1000, 0, 0, 8]);
    for (second, fragment) in fragments.iter().enumerate() {
        let kind = if second % 4 == 0 { 0x9000_0000 } else { 0 };
        index.extend(numbers(&[fragment.len() as u32, 1000, kind]));
    }
    let file = [
        movie(1, 0, true),
        boxed(b"sidx", &index),
        fragments.concat(),
    ]
    .concat();
    let mut input = whole(&file);
    let mut mp4 = Mp4::new();
    while !matches!(mp4.next(&mut input), Ok(Event::Packet(_))) {}
    for (target, expected) in [(6, 4), (3, 0)] {
        mp4.seek(target * SECOND, &mut input).unwrap();
        let packets = read(&mut mp4, &mut input).0;
        assert_eq!(
            (packets[0].time, packets[0].is_key),
            (expected * SECOND, true)
        );
    }
}

#[test]
fn a_long_preparation_isnt_heard() {
    for early in [0, 312, 960, 3840] {
        let file = [webm(&[SOUND], early), packets(sound(0..1).collect())].concat();
        assert_eq!(
            decode(file, 48_000).unwrap()[0].len(),
            48_000 - usize::from(early)
        );
    }
}

#[test]
fn odd_files_do_no_harm() {
    // Each size is the one before and the largest step.
    let mut sizes = vec![0xFF, 0xFF];
    (0..254).for_each(|_| sizes.extend([1, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]));
    let file = [webm(&[VIDEO], 0), block(VIDEO, 6, &sizes)].concat();
    assert!(matches!(
        read(&mut Webm::new(), &mut whole(&file)).1,
        Some(Stop::Broken(_))
    ));

    // All tracks together have a limit.
    let mut mp4 = Mp4::new();
    assert!(matches!(
        mp4.next(&mut whole(&movie(3, 1_500_000, false))),
        Err(Stop::Broken(_))
    ));
    assert!(mp4.next(&mut whole(&movie(2, 1_500_000, false))).is_ok());

    // One sample in a second, and more channels than there can be.
    let mut slow = wave(1);
    slow.truncate(4044);
    slow[24..28].copy_from_slice(&1_u32.to_le_bytes());
    assert!(decode(slow, 48_000).is_err());
    // It isn't long, but would be at the new rate.
    let mut low = wave(1);
    low[24..28].copy_from_slice(&1000_u32.to_le_bytes());
    assert!(decode(low.clone(), 48_000).is_ok());
    assert!(decode(low, 768_000).is_err());
    let mut many = wave(1);
    many[22..24].copy_from_slice(&0xFFFF_u16.to_le_bytes());
    assert!(decode([b"junk".to_vec(), many].concat(), 48_000).is_err());
}

/// Not every server can send a part of a file.
#[test]
fn a_sound_is_heard_again_without_another_request() {
    for file in [
        wave(1),
        include_bytes!("sound.mp3").to_vec(),
        include_bytes!("sound.ogg").to_vec(),
    ] {
        let mut input = Loading::new(Box::new(|_| {}));
        input.push(file);
        input.end();
        let mut demuxer = files::open(&mut input).unwrap();
        let all = read(&mut *demuxer, &mut input);
        assert!(all.0.len() > 2);
        for start in [all.0.len() / 2, 0] {
            demuxer.seek(all.0[start].time, &mut input).unwrap();
            let again = read(&mut *demuxer, &mut input);
            assert_eq!(again.1, None);
            // Some formats start a bit earlier.
            assert!(again.0.len() >= all.0.len() - start);
            assert_eq!(again.0.last(), all.0.last());
        }
    }
}

#[test]
fn a_stream_is_let_go_after_it_was_played() {
    const PIECE: usize = 1 << 20;
    let loading = Loading::new(Box::new(|_| {}));
    let mut input = loading.clone();
    for index in 0..1200 {
        loading.push(vec![0; PIECE]);
        // A bit behind what arrives.
        let at = u64::saturating_sub(index, 5) * PIECE as u64;
        assert_eq!(input.read(at, PIECE).unwrap().len(), PIECE);
    }
    assert!(loading.kept() <= 512 * PIECE);
    // What isn't there any more can't be loaded again, but the rest is still there.
    assert!(input.read(0, 10).is_err());
    assert!(input.read(900 * PIECE as u64, PIECE).is_ok());

    // Nobody plays this one.
    let loading = Loading::new(Box::new(|_| {}));
    for _ in 0..600 {
        loading.push(vec![0; PIECE]);
    }
    assert!(loading.clone().read(0, 10).is_err());
    assert_eq!(loading.kept(), 0);
}

#[test]
fn a_read_doesnt_look_at_all_that_waits() {
    let mut loading = Loading::new(Box::new(|_| {}));
    for _ in 0..100_000 {
        loading.push(vec![0; 1000]);
    }
    let start = Instant::now();
    for index in 0..2000 {
        assert_eq!(loading.read(index * 100, 12).unwrap().len(), 12);
    }
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
}

/// A file can say that something is at any place, and a server can answer anything.
#[test]
fn a_place_at_the_very_end_does_no_harm() {
    let (sender, needs) = mpsc::channel();
    let loading = Loading::new(Box::new(move |need| {
        let _ = sender.send(need);
    }));
    loading.set_can_jump(true);
    loading.set_size(u64::MAX);
    let mut input = loading.clone();
    let reader = thread::spawn(move || input.read(u64::MAX - 20, 10));
    while let Ok(need) = needs.recv_timeout(Duration::from_secs(1)) {
        if let Need::From(_, answer) = need {
            let (done, wait) = servo_base::generic_channel::channel().unwrap();
            answer.send((true, done)).unwrap();
            wait.recv().unwrap();
            loading.push(vec![0; 5]);
            loading.push(vec![0; 100]);
        }
    }
    let _ = reader.join().unwrap();
    assert!(loading.kept() < 200);
}

/// The page would stop the new request otherwise.
#[test]
fn a_pause_comes_before_the_next_request() {
    let asked = Arc::new(Mutex::new(vec![]));
    let list = asked.clone();
    let loading = Loading::new(Box::new(move |need| match need {
        Need::Pause => {
            // Whoever reads has time to ask for something else.
            thread::sleep(Duration::from_millis(100));
            list.lock().unwrap().push("pause");
        }
        Need::From(_, answer) => {
            list.lock().unwrap().push("load");
            let (done, _) = servo_base::generic_channel::channel().unwrap();
            let _ = answer.send((false, done));
        }
        Need::Data => {}
    }));
    loading.set_can_jump(true);
    let mut input = loading.clone();
    let reader = thread::spawn(move || (input.read(0, 10), input.read(1 << 40, 10)));
    loading.push(vec![0; 25 << 20]);
    let _ = reader.join().unwrap();
    assert_eq!(*asked.lock().unwrap(), ["pause", "load"]);
}

#[derive(Default)]
struct Times(Vec<Time>);

impl Show for Times {
    fn wants(&mut self, time: Time) -> bool {
        self.0.push(time);
        false
    }

    fn show(&mut self, _: Picture) {}
}

/// 16 pictures with a key at the first and the ninth.
#[test]
fn a_broken_picture_is_passed() {
    let mut rest = &include_bytes!("av1.ivf")[32..];
    let mut packets = vec![];
    while let Some((head, after)) = rest.split_first_chunk::<12>() {
        let (data, after) =
            after.split_at(u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize);
        packets.push(data.to_vec());
        rest = after;
    }
    assert_eq!(packets.len(), 16);
    let track = Track {
        id: 1,
        codec: Codec::Av1,
        setup: vec![],
        width: 64,
        height: 64,
        rate: 0,
        channels: 0,
    };
    for broken in [None, Some(1), Some(3), Some(7)] {
        let mut decoder = pictures::decoder(&track).unwrap();
        let mut times = Times::default();
        for (index, data) in packets.iter().enumerate() {
            let mut data = data.clone();
            if broken == Some(index) {
                data.truncate(data.len() * 2 / 3);
            }
            let packet = Packet {
                track: 1,
                time: index as Time,
                decode_time: index as Time,
                duration: None,
                is_key: index % 8 == 0,
                data,
                setup: None,
            };
            let _ = decoder.decode(&packet, &mut times);
        }
        decoder.finish(&mut times);
        let first = broken.unwrap_or(0) as Time;
        assert!(
            times
                .0
                .iter()
                .all(|&time| time < first || time >= 8 || broken.is_none()),
            "{broken:?} {:?}",
            times.0
        );
        assert_eq!(
            times.0.iter().filter(|&&time| time >= 8).count(),
            8,
            "{broken:?}"
        );
    }
}

/// A call often begins with sound, and its pictures come later.
#[test]
fn a_live_player_follows_the_tracks_of_its_stream() {
    let (sender, events) = mpsc::channel();
    let callback = GenericCallback::new(move |event: Result<PlayerEvent, _>| {
        let _ = sender.send(event.unwrap());
    });
    let count = Arc::new(Mutex::new(0));
    let renderer: Arc<Mutex<dyn VideoFrameRenderer>> = Arc::new(Mutex::new(Counter(count.clone())));
    let page = ClientContextId::build(1, 2);
    let player = live::Player::new(page, callback.unwrap(), Some(renderer), None);
    let (voice, camera) = (
        Source::new(MediaStreamType::Audio),
        Source::new(MediaStreamType::Video),
    );
    let (sound, pictures) = (LiveTrack::new(&voice), LiveTrack::new(&camera));
    let picture = Frame {
        width: 2,
        height: 2,
        pixels: Arc::new(vec![255; 16]),
    };
    let shown = || {
        camera.push_picture(&picture);
        std::mem::take(&mut *count.lock().unwrap())
    };
    player.set_stream(&sound.id(), true).unwrap();
    player.play().unwrap();
    assert_eq!(shown(), 0);

    player.set_stream(&sound.id(), false).unwrap();
    player.set_stream(&pictures.id(), true).unwrap();
    assert_eq!(shown(), 1);
    // Only the first pictures are shown, each of them once.
    let other = pictures.fork();
    for (number, track) in [&sound, &pictures, &other].iter().enumerate() {
        player.set_stream(&track.id(), number == 2).unwrap();
    }
    assert_eq!(shown(), 1);

    let has_ended = || {
        thread::sleep(Duration::from_millis(100));
        (events.try_iter()).any(|it| matches!(it, PlayerEvent::EndOfStream))
    };
    // One that is stopped shows nothing, although its copy goes on. The page hears of it, so that it
    // can choose the next one.
    assert!(!has_ended());
    pictures.stop();
    assert_eq!(shown(), 0);
    assert!(has_ended());
    player.set_stream(&other.id(), true).unwrap();
    assert_eq!(shown(), 1);
    player.end_of_stream().unwrap();
    assert_eq!(shown(), 0);

    assert!(!has_ended());
    player.set_stream(&other.id(), true).unwrap();
    other.stop();
    assert!(has_ended());
}

#[test]
fn a_live_player_mixes_the_sounds_of_its_stream() {
    let wire = Wire::new(48_000.);
    wire.set_secret(false);
    let callback = GenericCallback::new(|_: Result<PlayerEvent, _>| {});
    let page = ClientContextId::build(1, 3);
    let player = live::Player::new(page, callback.unwrap(), None, Some(wire.clone()));
    let sources = [(); 2].map(|()| Source::new(MediaStreamType::Audio));
    let tracks = sources.each_ref().map(LiveTrack::new);
    player.set_stream(&tracks[0].id(), false).unwrap();
    player.set_stream(&tracks[1].id(), true).unwrap();
    player.play().unwrap();
    // The loudest sample of the second half.
    let hear = |sources: &[Arc<Source>]| {
        let mut heard = vec![];
        for _ in 0..60 {
            for source in sources {
                source.push_sound(&[[0.25; 2]; 480]);
            }
            for _ in 0..4 {
                let block = wire.pull();
                if !block.is_empty() {
                    heard.extend_from_slice(block.data_chan(0));
                }
                thread::sleep(Duration::from_micros(2400));
            }
        }
        let last = &heard[heard.len() / 2..];
        last.iter().fold(0_f32, |most, value| most.max(*value))
    };
    assert_eq!(hear(&sources), 0.5);
    // One that says nothing for a while doesn't hold up the other one.
    assert_eq!(hear(&sources[..1]), 0.25);
}
