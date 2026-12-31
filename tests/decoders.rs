//! Starts, uses and ends the processes that decode videos. This program takes the place of the
//! browser, of a page process and of the decoder processes, all in the real sandbox. On Linux, this
//! loads the decoder for H.264 from Cisco:
//!
//!     cargo test --test decoders -- --ignored

use std::error::Error;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use ipc_channel::TryRecvError;
use ipc_channel::ipc::{self, IpcOneShotServer, IpcReceiver, IpcSender};
use rustybrowser_media::decoders::{self, Remote};
use rustybrowser_media::demux::{Demuxer, Event, Packet, Pieces, Time, Track};
use rustybrowser_media::mp4::Mp4;
use rustybrowser_media::pictures::{Decoder, Picture, Show};
use rustybrowser_media::sounds::{Ending, Sounds};
use rustybrowser_media::system;
use serde::{Deserialize, Serialize};

#[path = "../src/sandbox/mod.rs"]
#[allow(dead_code, unused_imports)]
mod sandbox;

const PAGE: &str = "--page";
/// Names the file where each decoder process writes its number when it starts.
const STARTS: &str = "DECODER_STARTS";
/// It has thirty pictures.
const VIDEO: &[u8] = include_bytes!("../media/tests/linux-exact.mp4");
const PICTURES: usize = 30;
/// More than a page can use at once.
const VIDEOS: usize = 24;
/// Longer than this takes on a slow computer.
const LONG: Duration = Duration::from_secs(120);

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        [decoders::ARGUMENT, token] => {
            // Only the first start of the process can do this, before it's in the sandbox.
            if let Some(path) = env::var_os(STARTS)
                && let Ok(mut file) = fs::OpenOptions::new().append(true).open(path)
            {
                writeln!(file, "{}", process::id())?;
            }
            #[cfg(unix)]
            sandbox::clean_environment()?;
            system::prepare();
            sandbox::enter(token)?;
            decoders::run(token.to_owned())
        }
        [PAGE, token] => {
            sandbox::enter(token)?;
            page(token)
        }
        _ if args.contains(&"--ignored") => browser(),
        _ => {
            println!("skipped, because this needs `-- --ignored`");
            Ok(())
        }
    }
}

#[derive(Deserialize, Serialize)]
enum Order {
    /// Plays this many videos at once.
    Play(usize),
    /// Plays the first half of a video.
    Start,
    /// Plays the rest of it. Both halves count.
    GoOn,
}

#[derive(Deserialize, Serialize)]
struct Setup {
    sounds: Sounds,
    orders: IpcReceiver<Order>,
    /// The number of pictures of each video. It's `None` if nothing can be decoded any more.
    results: IpcSender<Vec<Option<usize>>>,
}

fn separate_processes() {
    servo_config::opts::initialize_options(servo_config::opts::Opts {
        multiprocess: true,
        ..Default::default()
    });
}

fn page(token: &str) -> Result<(), Box<dyn Error>> {
    separate_processes();
    let (sender, receiver) = ipc::channel::<Setup>()?;
    IpcSender::connect(token.to_owned())?.send(sender)?;
    let setup = receiver.recv().map_err(|error| error.to_string())?;
    setup.sounds.start();
    let (track, packets) = read();
    let (first, rest) = packets.split_at(packets.len() / 2);
    let mut started = None;
    while let Ok(order) = setup.orders.recv() {
        let result = match order {
            Order::Play(count) => thread::scope(|scope| {
                let play = || {
                    let mut decoder = Remote::open(&track)?;
                    let count = play(&mut decoder, &mut Count::default(), &packets, true);
                    // Like a video that is paused at its end.
                    (!decoder.is_gone()).then_some((count, decoder))
                };
                let videos: Vec<_> = (0..count).map(|_| scope.spawn(play)).collect();
                let videos: Vec<_> = videos
                    .into_iter()
                    .map(|video| video.join().unwrap())
                    .collect();
                videos
                    .iter()
                    .map(|video| video.as_ref().map(|(count, _)| *count))
                    .collect()
            }),
            Order::Start => {
                started = Remote::open(&track).map(|decoder| (decoder, Count::default()));
                let video = started.as_mut();
                vec![video.map(|(decoder, count)| play(decoder, count, first, false))]
            }
            Order::GoOn => {
                let video = started.as_mut();
                vec![video.map(|(decoder, count)| play(decoder, count, rest, true))]
            }
        };
        setup.results.send(result)?;
    }
    Ok(())
}

fn read() -> (Track, Vec<Packet>) {
    let mut input = Pieces::default();
    input.push(VIDEO);
    input.is_complete = true;
    let (mut reader, mut tracks, mut packets) = (Mp4::new(), vec![], vec![]);
    loop {
        match reader.next(&mut input) {
            Ok(Event::Header(header)) => tracks = header.tracks,
            Ok(Event::Packet(packet)) => packets.push(packet),
            Ok(Event::End) => return (tracks.remove(0), packets),
            Ok(_) => {}
            Err(error) => panic!("{error:?}"),
        }
    }
}

/// Counts the pictures, and leaves out those that come again, as the player does.
#[derive(Default)]
struct Count(usize, Option<Time>);

impl Show for Count {
    fn wants(&mut self, time: Time) -> bool {
        let is_new = self.1.is_none_or(|last| last < time);
        if is_new {
            self.1 = Some(time);
        }
        is_new
    }

    fn show(&mut self, _picture: Picture) {
        self.0 += 1;
    }
}

/// Gives out how many pictures there are up to here.
fn play(decoder: &mut Remote, count: &mut Count, packets: &[Packet], is_end: bool) -> usize {
    for packet in packets {
        let _ = decoder.decode(packet, count);
    }
    if is_end {
        decoder.finish(count);
    }
    count.0
}

/// A page process, seen from the browser.
struct Page {
    process: Child,
    orders: IpcSender<Order>,
    results: IpcReceiver<Vec<Option<usize>>>,
    _ending: Ending,
}

impl Page {
    fn new() -> Self {
        let (server, token) = IpcOneShotServer::<IpcSender<Setup>>::new().unwrap();
        let process = Command::new(env::current_exe().unwrap())
            .args([PAGE, &token])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let end = Instant::now() + LONG;
        let (_, setup) = server
            .accept_from(process.id(), || Instant::now() < end)
            .unwrap();
        let (orders, for_page) = ipc::channel().unwrap();
        let (for_browser, results) = ipc::channel().unwrap();
        let (sounds, ending) = Sounds::new().unwrap();
        setup
            .send(Setup {
                sounds,
                orders: for_page,
                results: for_browser,
            })
            .unwrap();
        Self {
            process,
            orders,
            results,
            _ending: ending,
        }
    }

    fn order(&self, order: Order) -> Vec<Option<usize>> {
        self.orders.send(order).unwrap();
        self.results
            .try_recv_timeout(LONG)
            .expect("the page should answer")
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        end(&mut self.process);
    }
}

fn end(process: &mut Child) {
    let _ = process.kill();
    #[cfg(windows)]
    ipc_channel::broker::end_process(process.id());
    let _ = process.wait();
}

/// Ends a decoder process as a crash would.
fn crash(process: u32) {
    #[cfg(windows)]
    ipc_channel::broker::end_process(process);
    #[cfg(unix)]
    // SAFETY: the call takes no pointers.
    assert_eq!(unsafe { libc::kill(process as i32, libc::SIGKILL) }, 0);
}

fn browser() -> Result<(), Box<dyn Error>> {
    sandbox::check()?;
    let path = env::temp_dir().join(format!("decoder-starts-{}", process::id()));
    fs::write(&path, "")?;
    // SAFETY: there are no other threads yet, and Windows allows this at any time.
    unsafe { env::set_var(STARTS, &path) };
    separate_processes();
    ipc::never_wait_for_other_processes();
    let starts = || -> Vec<u32> {
        let file = fs::read_to_string(&path).unwrap();
        file.lines().map(|line| line.parse().unwrap()).collect()
    };

    let page = Page::new();
    assert_eq!(page.order(Order::Play(1)), [Some(PICTURES)]);
    assert_eq!(page.order(Order::Play(VIDEOS)), [Some(PICTURES); VIDEOS]);
    assert_eq!(
        starts().len(),
        1,
        "a page should only have one decoder process"
    );
    println!("a page can have {VIDEOS} videos, with one decoder process");

    page.order(Order::Start);
    crash(starts()[0]);
    assert_eq!(page.order(Order::GoOn), [Some(PICTURES)]);
    assert_eq!(starts().len(), 2);
    println!("a video goes on after its decoder process has crashed");

    let mut crashes = 1;
    #[cfg(unix)]
    {
        // SAFETY: the call takes no pointers.
        assert_eq!(
            unsafe { libc::kill(*starts().last().unwrap() as i32, libc::SIGSTOP) },
            0
        );
        assert_eq!(page.order(Order::Play(1)), [Some(PICTURES)]);
        crashes += 1;
        println!("a decoder process that hangs is replaced");
    }

    // The browser stops after some, so that a video can't make it start processes forever.
    while page.order(Order::Play(1)) == [Some(PICTURES)] {
        crash(*starts().last().unwrap());
        crashes += 1;
        assert!(crashes < 10, "a page can always have new decoder processes");
    }
    assert_eq!(starts().len(), crashes);
    // Another page isn't concerned.
    assert_eq!(Page::new().order(Order::Play(1)), [Some(PICTURES)]);
    println!("after {crashes} crashes, a page gets no more decoder processes");

    channels_that_stay_open();
    println!("a decoder process ends with its page, whoever keeps the channels");
    fs::remove_file(&path)?;
    Ok(())
}

/// What a page process gets and sends, for one that does it in its own way.
#[derive(Deserialize, Serialize)]
enum OwnSender<T> {
    Ipc(IpcSender<T>),
    _Local,
}
#[derive(Deserialize, Serialize)]
enum OwnReceiver<T> {
    Ipc(IpcReceiver<T>),
    _Local,
}
#[derive(Deserialize, Serialize)]
struct OwnSounds {
    requests: OwnSender<Request>,
    reports: Option<OwnReceiver<()>>,
}
#[derive(Deserialize, Serialize)]
enum Request {
    _Samples,
    _Play,
    _Clear,
    _Volume,
    _Close,
    Decode {
        track: Track,
        commands: OwnReceiver<()>,
        answers: OwnSender<u8>,
    },
}

/// Another process can keep the channels of a page process open. Here, that's this one.
fn channels_that_stay_open() {
    let (sounds, ending) = Sounds::new().unwrap();
    let (sender, receiver) = ipc::channel::<Sounds>().unwrap();
    sender.send(sounds).unwrap();
    let own: OwnSounds = receiver.to_opaque().to().recv().unwrap();
    let OwnSender::Ipc(requests) = &own.requests else {
        panic!("not between processes")
    };
    let (_commands, for_process) = ipc::channel().unwrap();
    let (for_browser, answers) = ipc::channel::<u8>().unwrap();
    let decode = Request::Decode {
        track: read().0,
        commands: OwnReceiver::Ipc(for_process),
        answers: OwnSender::Ipc(for_browser),
    };
    requests.send(decode).unwrap();
    // The first kind of answer says that the decoder is ready.
    assert_eq!(answers.try_recv_timeout(LONG).unwrap(), 0);
    let is_open = |wait| matches!(answers.try_recv_timeout(wait), Err(TryRecvError::Empty));
    assert!(is_open(Duration::from_secs(2)));
    drop(ending);
    // Without a reason, it would only end after thirty seconds.
    assert!(
        !is_open(Duration::from_secs(15)),
        "the decoder process is still there"
    );
}
