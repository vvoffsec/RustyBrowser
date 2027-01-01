//! Two calls of this browser talk to each other.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use rustybrowser_media::calls::sockets::{self, Caller, FromNetwork, Sockets, ToNetwork};
use rustybrowser_media::calls::{Call, ChannelConfig, Direction, Event, Flow, Sending, Wish};
use rustybrowser_media::live::{Frame, Listener, Source, Track};
use servo_base::generic_channel::{self, GenericSender};
use servo_media::streams::MediaStreamType;

/// Two computers on the internet, each behind a router that gives it another address.
#[derive(Default)]
struct Routers {
    /// Their addresses, as others see them.
    sides: Mutex<Vec<(SocketAddr, GenericSender<FromNetwork>)>>,
    loses_some: AtomicBool,
}

impl Routers {
    const SERVER: &str = "9.9.9.9:3478";

    fn plug(self: &Arc<Self>, to_page: GenericSender<FromNetwork>) {
        let (sender, from_page) = generic_channel::channel().unwrap();
        let mut sides = self.sides.lock().unwrap();
        let number = sides.len() as u8 + 1;
        let addresses = vec![SocketAddr::from(([240, 0, 0, number], 1000))];
        to_page
            .send(FromNetwork::Open { sender, addresses })
            .unwrap();
        let (address, port) = ([1, 2, 3, number], 5000_u16);
        let seen = SocketAddr::from((address, port));
        sides.push((seen, to_page.clone()));
        drop(sides);
        let server: SocketAddr = Self::SERVER.parse().unwrap();
        let this = self.clone();
        thread::spawn(move || {
            let mut count = 0;
            while let Ok(message) = from_page.recv() {
                let _ = match message {
                    ToNetwork::Find { host, port } => to_page.send(FromNetwork::Found {
                        host,
                        port,
                        addresses: vec![server],
                    }),
                    ToNetwork::Send { to, data } if to == server => {
                        let mut answer = data[..20].to_vec();
                        answer[..4].copy_from_slice(&[1, 1, 0, 12]);
                        answer.extend([0, 0x20, 0, 8, 0, 1]);
                        let content = port.to_be_bytes().into_iter().chain(address);
                        let key = [data[4], data[5]].into_iter().chain(data[4..8].to_vec());
                        answer.extend(content.zip(key).map(|(one, other)| one ^ other));
                        to_page.send(FromNetwork::Data {
                            from: server,
                            data: answer,
                        })
                    }
                    ToNetwork::Send { to, data } => {
                        count += 1;
                        let is_lost = this.loses_some.load(Ordering::Relaxed) && count % 15 == 0;
                        let sides = this.sides.lock().unwrap();
                        let Some((_, other)) = sides.iter().find(|it| it.0 == to && !is_lost)
                        else {
                            continue;
                        };
                        other.send(FromNetwork::Data { from: seen, data })
                    }
                    ToNetwork::Taken(_) => Ok(()),
                };
            }
        });
    }
}

struct Side {
    call: Call,
    events: Receiver<Event>,
    /// What came while it waited for the candidates.
    early: RefCell<VecDeque<Event>>,
    _sockets: Option<Sockets>,
}

impl Side {
    fn start(call: Call, routers: Option<&Arc<Routers>>) -> Self {
        let (sender, events) = mpsc::channel();
        let mut opened = None;
        let caller = Caller {
            site: "https://example.com".into(),
            is_trusted: false,
            has_proxy: false,
        };
        call.start(
            &["stun:stun.example.com".into()],
            |to_page| match routers {
                Some(routers) => routers.plug(to_page),
                None => opened = sockets::open(caller, to_page),
            },
            move |event| drop(sender.send(event)),
        );
        Self {
            call,
            events,
            early: RefCell::default(),
            _sockets: opened,
        }
    }

    fn wait<T>(&self, mut wanted: impl FnMut(Event) -> Option<T>) -> T {
        loop {
            let early = self.early.borrow_mut().pop_front();
            let event = early.unwrap_or_else(|| {
                let event = self.events.recv_timeout(Duration::from_secs(10));
                event.expect("nothing happened")
            });
            if let Some(found) = wanted(event) {
                return found;
            }
        }
    }

    fn candidates(&self) -> Vec<String> {
        let (mut all, mut others) = (vec![], VecDeque::new());
        self.wait(|event| {
            match event {
                Event::Candidate(Some(candidate)) => all.push(candidate),
                Event::Candidate(None) => return Some(()),
                _ => others.push_back(event),
            }
            None
        });
        self.early.borrow_mut().append(&mut others);
        all
    }
}

/// Lets them find each other, as pages do it over their server.
fn connect(
    one: Call,
    other: Call,
    wishes: &mut [Wish],
    routers: Option<&Arc<Routers>>,
) -> (Side, Side) {
    let offer = one.create_offer(wishes, false).unwrap();
    let one = Side::start(one, routers);
    other.take_offer(&offer).unwrap();
    let answer = other.create_answer(wishes).unwrap();
    other.answered();
    let other = Side::start(other, routers);
    one.call.take_answer(&answer).unwrap();
    for (from, to) in [(&one, &other), (&other, &one)] {
        for candidate in from.candidates() {
            // Pages don't get to know other addresses than those on the internet.
            let is_fit = candidate.contains(".local ") || candidate.contains(" 1.2.3.");
            assert!(is_fit, "{candidate}");
            to.call.add_candidate(&candidate).unwrap();
        }
    }
    (one, other)
}

#[test]
fn messages_arrive() {
    let one = Call::default();
    let config = ChannelConfig {
        label: "chat".into(),
        ..ChannelConfig::default()
    };
    let channel = one.add_channel(config).unwrap();
    assert!(one.wants_messages());
    let (one, other) = connect(one, Call::default(), &mut [], None);
    one.wait(|event| matches!(event, Event::ChannelOpen(it, _) if it == channel).then_some(()));
    let (theirs, config) = other.wait(|event| match event {
        Event::NewChannel(number, config, _) => Some((number, config)),
        _ => None,
    });
    assert_eq!(config.label, "chat");

    let long = vec![7; 250_000];
    assert!(one.call.send(channel, true, "hé".as_bytes()));
    // It gets lost, but those after it don't.
    assert!(one.call.send(channel, true, b""));
    assert!(one.call.send(channel, false, &long));
    let message = || {
        other.wait(|event| match event {
            Event::Message { is_text, data, .. } => Some((is_text, data)),
            _ => None,
        })
    };
    assert_eq!(message(), (true, "hé".into()));
    assert_eq!(message(), (false, long));

    // A second one needs no new agreement, and the other side can write too.
    let second = other.call.add_channel(ChannelConfig::default()).unwrap();
    assert!(!other.call.wants_messages());
    other.wait(|event| matches!(event, Event::ChannelOpen(it, _) if it == second).then_some(()));
    assert!(other.call.send(theirs, true, b"yes"));
    one.wait(|event| matches!(event, Event::Message { .. }).then_some(()));

    // One that is closed before it opened stays closed.
    let third = one.call.add_channel(ChannelConfig::default()).unwrap();
    one.call.close_channel(third);
    one.wait(|event| matches!(event, Event::ChannelClosed(it) if it == third).then_some(()));
    assert!(one.call.send(channel, true, b"still here"));
    assert_eq!(message(), (true, "still here".into()));

    other.call.close();
    one.wait(|event| matches!(event, Event::ChannelClosed(it) if it == channel).then_some(()));
    one.wait(|event| matches!(event, Event::Left).then_some(()));
}

/// What a page would play.
#[derive(Default)]
struct Played {
    /// How loud a tone of 440 Hz is, and how many samples there were.
    tone: Mutex<(f64, f64, usize)>,
    pictures: AtomicU32,
    last: Mutex<Option<Frame>>,
}

impl Listener for Played {
    fn hear(&self, sound: &[[f32; 2]]) {
        let (sine, cosine, count) = &mut *self.tone.lock().unwrap();
        for [left, _] in sound {
            let angle = *count as f64 * 440. * std::f64::consts::TAU / 48_000.;
            *sine += f64::from(*left) * angle.sin();
            *cosine += f64::from(*left) * angle.cos();
            *count += 1;
        }
    }

    fn see(&self, picture: &Frame) {
        self.pictures.fetch_add(1, Ordering::Relaxed);
        *self.last.lock().unwrap() = Some(picture.clone());
    }
}

/// A tone, and pictures that are blue on the left and red on the right.
fn play(sound: &Source, pictures: &Source, time: Duration) {
    let (width, height) = (320, 240);
    let pixel = |number| {
        if number % width < width / 2 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        }
    };
    let picture = Frame {
        width,
        height,
        pixels: Arc::new((0..width * height).flat_map(pixel).collect()),
    };
    let start = Instant::now();
    for step in 0..(time.as_millis() / 10) as u32 {
        let tone = (0..480).map(|sample| {
            let time = f64::from(step * 480 + sample) / 48_000.;
            [(0.5 * (time * 440. * std::f64::consts::TAU).sin()) as f32; 2]
        });
        sound.push_sound(&tone.collect::<Vec<_>>());
        if step % 4 == 0 {
            pictures.push_picture(&picture);
        }
        let next = start + Duration::from_millis(10) * (step + 1);
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
}

#[test]
fn sound_and_pictures_arrive() {
    call(None);
}

#[test]
fn a_call_gets_through_routers_that_lose_something() {
    call(Some(&Arc::default()));
}

fn call(routers: Option<&Arc<Routers>>) {
    let kinds = [MediaStreamType::Audio, MediaStreamType::Video];
    let mut wishes = kinds.map(|kind| Wish {
        mid: None,
        is_sound: kind == MediaStreamType::Audio,
        direction: Direction::SendRecv,
        streams: vec!["me".into()],
        track: format!("{kind:?}"),
        is_stopped: false,
    });
    let (one, other) = connect(Call::default(), Call::default(), &mut wishes, routers);
    let from = kinds.map(Source::new);
    let tracks = [0, 1].map(|it| Track::new(&from[it]));
    let to = kinds.map(Source::new);
    let arriving = [0, 1].map(|it| Track::new(&to[it]));
    let played = Arc::new(Played::default());
    for track in &arriving {
        let listener: Weak<Played> = Arc::downgrade(&played);
        track.lead_to(listener);
    }
    let mid = |it: usize| wishes[it].mid.clone().unwrap();
    let send = |kinds: &[usize]| {
        let flow = |it: &usize| Flow {
            mid: mid(*it),
            sends: Some(Sending {
                track: tracks[*it].clone(),
                most: None,
                scale: 1.,
            }),
            receives: None,
        };
        one.call.let_flow(kinds.iter().map(flow).collect());
    };
    send(&[0, 1]);
    let receive = |it: usize| Flow {
        mid: mid(it),
        sends: None,
        receives: Some(to[it].clone()),
    };
    other.call.let_flow(vec![receive(0), receive(1)]);
    other.wait(|event| matches!(event, Event::Encrypted).then_some(()));
    one.wait(|event| matches!(event, Event::Encrypted).then_some(()));
    if let Some(routers) = routers {
        routers.loses_some.store(true, Ordering::Relaxed);
    }
    play(&from[0], &from[1], Duration::from_secs(2));

    let mut begun = vec![];
    other.wait(|event| {
        if let Event::Flows(mid) = event {
            begun.push(mid);
        }
        (begun.len() == 2).then_some(())
    });
    let (sine, cosine, count) = *played.tone.lock().unwrap();
    let loudness = 2. * sine.hypot(cosine) / count as f64;
    assert!(count > 80_000, "only {count} samples arrived");
    assert!((0.3..0.6).contains(&loudness), "{loudness}");
    let pictures = played.pictures.load(Ordering::Relaxed);
    // A busy computer leaves some of the 50 out.
    assert!(pictures > 20, "only {pictures} pictures arrived");
    let last = played.last.lock().unwrap().take().unwrap();
    assert_eq!((last.width, last.height), (320, 240));
    let [blue, _, red, _] = last.pixels.as_chunks().0[120 * 320 + 40];
    assert!(blue > 200 && red < 50, "{blue} {red}");
    let [blue, _, red, _] = last.pixels.as_chunks().0[120 * 320 + 280];
    assert!(blue < 50 && red > 200, "{blue} {red}");

    // Nothing more comes from a track that was stopped, although its copy goes on.
    let _copy = tracks[0].fork();
    tracks[0].stop();
    thread::sleep(Duration::from_millis(500));
    let samples = || played.tone.lock().unwrap().2;
    let before = samples();
    play(&from[0], &from[1], Duration::from_millis(500));
    assert_eq!(samples(), before);

    // Nothing more comes once the page takes the track away.
    send(&[0]);
    thread::sleep(Duration::from_millis(200));
    let pictures = played.pictures.load(Ordering::Relaxed);
    play(&from[0], &from[1], Duration::from_millis(500));
    assert_eq!(played.pictures.load(Ordering::Relaxed), pictures);
}

#[test]
fn a_call_without_an_answer_says_so() {
    let one = Call::default();
    one.add_channel(ChannelConfig::default()).unwrap();
    assert!(one.take_answer("v=0\r\n").is_err());
    one.create_offer(&mut [], false).unwrap();
    assert!(one.take_answer("nonsense").is_err());
}

#[test]
fn channels_with_an_id_of_the_page_open_once() {
    let config = |id| ChannelConfig {
        negotiated: Some(id),
        ..ChannelConfig::default()
    };
    let sides = [Call::default(), Call::default()];
    for side in &sides {
        assert_eq!(side.add_channel(config(0)), Some(0));
        assert_eq!(side.add_channel(config(0)), None);
        assert_eq!(side.add_channel(config(u16::MAX - 1)), None);
        // Each offer starts again, also after one that was given up.
        side.create_offer(&mut [], false).unwrap();
        side.create_offer(&mut [], false).unwrap();
        side.forget_offer();
        // Its id is free again at once, because the other side never knew it.
        side.add_channel(config(7)).unwrap();
        side.close_channel(1);
        assert_eq!(side.add_channel(config(7)), Some(2));
    }
    let [one, other] = sides;
    // This one gets an id that is free.
    assert_eq!(one.add_channel(ChannelConfig::default()), Some(3));
    let (one, other) = connect(one, other, &mut [], None);
    let mut open = vec![];
    one.wait(|event| {
        if let Event::ChannelOpen(number, id) = event {
            open.push((number, id));
        }
        (open.len() == 3).then_some(())
    });
    open.sort();
    assert_eq!(open[..2], [(0, 0), (2, 7)]);
    assert!(![0, 7].contains(&open[2].1), "{open:?}");
    let mut seen = vec![];
    other.wait(|event| {
        match event {
            Event::ChannelOpen(number, _) => seen.push(number),
            Event::NewChannel(number, ..) => seen.push(number),
            _ => {}
        }
        (seen.len() == 3).then_some(())
    });
    seen.sort();
    assert_eq!(seen, [0, 2, 3]);
    // That of the other side is taken too.
    assert_eq!(other.call.add_channel(config(open[2].1)), None);
    assert!(one.call.send(2, true, b"seven"));
    let heard = other.wait(|event| match event {
        Event::Message { channel, data, .. } => Some((channel, data)),
        _ => None,
    });
    assert_eq!(heard, (2, b"seven".to_vec()));
}

#[test]
fn messages_that_the_other_side_refuses_arent_offered_again() {
    let one = Call::default();
    one.add_channel(ChannelConfig::default()).unwrap();
    let mut wishes = [Wish {
        mid: None,
        is_sound: true,
        direction: Direction::SendRecv,
        streams: vec![],
        track: "voice".into(),
        is_stopped: false,
    }];
    let offer = one.create_offer(&mut wishes, false).unwrap();
    let one = Side::start(one, None);
    let other = Call::default();
    other.take_offer(&offer).unwrap();
    let answer = other.create_answer(&wishes).unwrap();
    // As somebody answers who only knows calls.
    let refused = answer.lines().map(|line| {
        let line = line.replace("m=application 9 ", "m=application 0 ");
        let group = line.strip_prefix("a=group:BUNDLE ");
        let mid = wishes[0].mid.as_deref().unwrap();
        group
            .map(|_| format!("a=group:BUNDLE {mid}"))
            .unwrap_or(line)
    });
    let refused = refused.collect::<Vec<_>>().join("\r\n") + "\r\n";
    one.call.take_answer(&refused).unwrap();
    one.wait(|event| matches!(event, Event::ChannelClosed(0)).then_some(()));
    assert!(!one.call.wants_messages());
    // Other offers don't look for a new way.
    let name = |offer: &str| {
        let line = offer.lines().find(|it| it.starts_with("a=ice-ufrag:"));
        line.unwrap().to_owned()
    };
    wishes[0].direction = Direction::SendOnly;
    let next = one.call.create_offer(&mut wishes, false).unwrap();
    assert_eq!(name(&next), name(&offer));
    // The next one is a new try.
    one.call.add_channel(ChannelConfig::default()).unwrap();
    assert!(one.call.wants_messages());
    one.call.create_offer(&mut wishes, false).unwrap();
}

/// The ids of a side's channels, once `count` of them are open.
fn ids(side: &Side, count: usize) -> Vec<(usize, u16)> {
    let mut open = vec![];
    side.wait(|event| {
        if let Event::ChannelOpen(number, id) = event {
            open.push((number, id));
        }
        (open.len() == count).then_some(())
    });
    open.sort();
    open
}

fn with_id(id: u16) -> ChannelConfig {
    ChannelConfig {
        negotiated: Some(id),
        ..ChannelConfig::default()
    }
}

#[test]
fn a_channel_with_an_id_opens_late() {
    let sides = [Call::default(), Call::default()];
    for side in &sides {
        side.add_channel(with_id(0)).unwrap();
    }
    let [one, other] = sides;
    let (one, other) = connect(one, other, &mut [], None);
    assert_eq!(ids(&one, 1), [(0, 0)]);
    assert_eq!(ids(&other, 1), [(0, 0)]);
    one.call.add_channel(with_id(9)).unwrap();
    assert_eq!(ids(&one, 1), [(1, 9)]);
    // Nobody hears this one.
    assert!(one.call.send(1, true, b"early"));
    assert!(one.call.send(0, true, b"first"));
    other.wait(|event| matches!(event, Event::Message { .. }).then_some(()));
    other.call.add_channel(with_id(9)).unwrap();
    assert_eq!(ids(&other, 1), [(1, 9)]);
    assert!(one.call.send(1, true, b"late"));
    let heard = other.wait(|event| match event {
        Event::Message { channel, data, .. } => Some((channel, data)),
        _ => None,
    });
    assert_eq!(heard, (1, b"late".to_vec()));
}

/// Both sides have begun with sound alone, and want messages later.
#[test]
fn channels_get_different_ids_during_a_call() {
    let mut wishes = [Wish {
        mid: None,
        is_sound: true,
        direction: Direction::SendRecv,
        streams: vec![],
        track: "voice".into(),
        is_stopped: false,
    }];
    let (one, other) = connect(Call::default(), Call::default(), &mut wishes, None);
    for side in [&one, &other] {
        side.wait(|event| matches!(event, Event::Encrypted).then_some(()));
    }
    // The first gets one that is free, and that is neither of the others.
    for id in [None, Some(0), Some(1)] {
        let config = ChannelConfig {
            negotiated: id,
            ..ChannelConfig::default()
        };
        one.call.add_channel(config).unwrap();
    }
    let offer = one.call.create_offer(&mut wishes, false).unwrap();
    other.call.take_offer(&offer).unwrap();
    let answer = other.call.create_answer(&wishes).unwrap();
    other.call.answered();
    one.call.take_answer(&answer).unwrap();
    let open = ids(&one, 3);
    assert_eq!(open[1..], [(1, 0), (2, 1)]);
    assert!(open[0].1 > 1, "{open:?}");
}

/// The way for messages opens while the other side still thinks about the next offer.
#[test]
fn an_offer_stays_good_while_channels_open() {
    let sides = [Call::default(), Call::default()];
    let mut wishes = [Wish {
        mid: None,
        is_sound: true,
        direction: Direction::SendRecv,
        streams: vec![],
        track: "voice".into(),
        is_stopped: false,
    }];
    let [one, other] = sides;
    one.add_channel(ChannelConfig::default()).unwrap();
    let offer = one.create_offer(&mut [], false).unwrap();
    let one = Side::start(one, None);
    other.take_offer(&offer).unwrap();
    let answer = other.create_answer(&[]).unwrap();
    other.answered();
    let other = Side::start(other, None);
    one.call.take_answer(&answer).unwrap();
    let offer = one.call.create_offer(&mut wishes, false).unwrap();
    for (from, to) in [(&one, &other), (&other, &one)] {
        for candidate in from.candidates() {
            to.call.add_candidate(&candidate).unwrap();
        }
    }
    assert_eq!(ids(&one, 1).len(), 1);
    other.call.take_offer(&offer).unwrap();
    let answer = other.call.create_answer(&wishes).unwrap();
    one.call.take_answer(&answer).unwrap();
}

#[test]
fn an_answer_can_be_given_up() {
    let [one, other] = [Call::default(), Call::default()];
    one.add_channel(ChannelConfig::default()).unwrap();
    other
        .take_offer(&one.create_offer(&mut [], false).unwrap())
        .unwrap();
    other.create_answer(&[]).unwrap();
    assert!(other.create_offer(&mut [], false).is_err());
    other.forget_offer();
    other.create_offer(&mut [], false).unwrap();
}
