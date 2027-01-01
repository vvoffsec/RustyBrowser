//! Looks with the camera, in the browser process. Most systems only give it to one at a time, so all
//! who want it share it here, in the size that the first of them has asked for.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(windows)]
mod windows;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use log::warn;

#[cfg(target_os = "linux")]
use self::linux::Camera;
#[cfg(target_os = "macos")]
use self::macos::Camera;
#[cfg(windows)]
use self::windows::Camera;
use crate::microphone::{Ending, Failure};

/// The largest picture that is asked for, because all of them are copied several times.
const LARGEST: (u32, u32) = (1280, 720);
/// Cameras choose what they can do. This is the longest side that they can say.
const LONGEST_SIDE: u32 = 4096;
/// How long it waits for a picture at once. In between, it looks whether somebody still wants one.
const MOMENT: Duration = Duration::from_millis(200);
/// How often in a row there can be no picture. Some cameras need seconds to start.
const MOST_BROKEN: usize = 60;

/// With the bytes in the order blue, green, red and alpha.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

fn is_possible((width, height): (u32, u32)) -> bool {
    let sides = 1..=LONGEST_SIDE;
    sides.contains(&width) && sides.contains(&height)
}

/// Why there is no picture this time.
enum Trouble {
    /// The next one may be fine.
    Broken,
    Over(String),
}

type Seen = Result<Arc<Picture>, Failure>;

/// Who looks, by number.
static WATCHERS: Mutex<Watchers> = Mutex::new(Watchers {
    all: vec![],
    is_on: false,
});

struct Watchers {
    all: Vec<Watcher>,
    is_on: bool,
}

struct Watcher {
    number: u64,
    /// What it has asked for.
    size: (u32, u32),
    sender: SyncSender<Seen>,
}

fn watchers() -> MutexGuard<'static, Watchers> {
    WATCHERS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Watchers {
    /// Who hasn't taken the last picture yet misses this one.
    fn tell(&self, seen: &Seen) {
        for watcher in &self.all {
            let _ = watcher.sender.try_send(seen.clone());
        }
    }

    fn end(&mut self, failure: Failure) {
        self.tell(&Err(failure));
        self.all.clear();
    }
}

/// Dropping it ends it, and turns the camera off if nobody else looks.
pub struct Watching(u64);

impl Drop for Watching {
    fn drop(&mut self) {
        watchers().all.retain(|watcher| watcher.number != self.0);
    }
}

/// `take` gets each picture that it has time for, and says whether it wants more. It may wait. `end`
/// runs once that's over, and hears why if there never was a picture.
pub fn watch(
    (width, height): (u32, u32),
    mut take: impl FnMut(&Picture) -> bool + Send + 'static,
    end: impl FnOnce(Option<Failure>) + Send + 'static,
) -> Watching {
    static NUMBERS: AtomicU64 = AtomicU64::new(0);
    let watching = Watching(NUMBERS.fetch_add(1, Ordering::Relaxed));
    let (sender, seen) = mpsc::sync_channel::<Seen>(1);
    let number = watching.0;
    let mut ending = Ending::new(end);
    let run = move || {
        // Goes before the end.
        let _watching = Watching(number);
        loop {
            match seen.recv() {
                Ok(Ok(picture)) => {
                    ending.is_fine();
                    if !take(&picture) {
                        return;
                    }
                }
                Ok(Err(reason)) => return ending.fail(reason),
                // Nobody wants it any more.
                Err(_) => return ending.is_fine(),
            }
        }
    };
    if let Err(error) = thread::Builder::new().spawn(run) {
        warn!("The camera can't be used: {error}");
        return watching;
    }
    let size = (width.clamp(1, LARGEST.0), height.clamp(1, LARGEST.1));
    let mut watchers = watchers();
    watchers.all.push(Watcher {
        number,
        size,
        sender,
    });
    if !watchers.is_on {
        let camera = thread::Builder::new().name("Camera".to_owned());
        match camera.spawn(look) {
            Ok(_) => watchers.is_on = true,
            Err(error) => {
                warn!("The camera can't be used: {error}");
                watchers.end(Failure::Busy);
            }
        }
    }
    watching
}

/// If the camera's thread panics, the next one who looks can start it again.
struct OnPanic;

impl Drop for OnPanic {
    fn drop(&mut self) {
        if thread::panicking() {
            let mut watchers = watchers();
            watchers.is_on = false;
            watchers.end(Failure::Busy);
        }
    }
}

/// Goes on until nobody looks any more.
fn look() {
    let _guard = OnPanic;
    loop {
        let size = {
            let mut watchers = watchers();
            let Some(first) = watchers.all.first() else {
                watchers.is_on = false;
                return;
            };
            first.size
        };
        // It's off when this returns. Nobody has to wait for that, and who comes meanwhile gets it
        // next.
        use_camera(size);
    }
}

fn use_camera(size: (u32, u32)) {
    // The system may ask the person, and the page can be gone after that.
    #[cfg(target_os = "macos")]
    {
        if let Err(failure) = macos::may_see() {
            return watchers().end(failure);
        }
        if watchers().all.is_empty() {
            return;
        }
    }
    let mut camera = match Camera::open(size) {
        Ok(camera) => camera,
        Err(failure) => return watchers().end(failure),
    };
    let mut broken = 0;
    while !watchers().all.is_empty() {
        match camera.next() {
            Ok(picture) => {
                broken = 0;
                watchers().tell(&Ok(Arc::new(picture)));
            }
            Err(Trouble::Broken) if broken < MOST_BROKEN => broken += 1,
            Err(trouble) => {
                if let Trouble::Over(reason) = trouble {
                    warn!("The camera has stopped: {reason}");
                }
                return watchers().end(Failure::Busy);
            }
        }
    }
}
