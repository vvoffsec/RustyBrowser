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
#[cfg(not(windows))]
use std::time::Duration;

use log::warn;

#[cfg(target_os = "linux")]
use self::linux::Camera;
#[cfg(target_os = "macos")]
use self::macos::Camera;
#[cfg(windows)]
use self::windows::Camera;
use crate::microphone::Failure;

/// The largest picture that is asked for, because all of them are copied several times.
const LARGEST: (u32, u32) = (1280, 720);
/// How long it waits for a picture at once. In between, it looks whether somebody still wants one.
#[cfg(not(windows))]
const MOMENT: Duration = Duration::from_millis(200);
/// How often in a row there can be no picture. Some cameras need seconds to start.
const MOST_BROKEN: usize = 60;

/// With the bytes in the order blue, green, red and alpha.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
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
    all: Vec<(u64, SyncSender<Seen>)>,
    is_on: bool,
}

fn watchers() -> MutexGuard<'static, Watchers> {
    WATCHERS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Watchers {
    /// Who hasn't taken the last picture yet misses this one.
    fn tell(&self, seen: &Seen) {
        for (_, watcher) in &self.all {
            let _ = watcher.try_send(seen.clone());
        }
    }
}

/// Dropping it ends it, and turns the camera off if nobody else looks.
pub struct Watching(u64);

impl Drop for Watching {
    fn drop(&mut self) {
        watchers().all.retain(|(number, _)| *number != self.0);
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
    let run = move || {
        let mut failure = None;
        while let Ok(seen) = seen.recv() {
            match seen {
                Ok(picture) if take(&picture) => {}
                Ok(_) => break,
                Err(reason) => {
                    failure = Some(reason);
                    break;
                }
            }
        }
        drop(Watching(number));
        end(failure);
    };
    if let Err(error) = thread::Builder::new().spawn(run) {
        warn!("The camera can't be used: {error}");
        return watching;
    }
    let size = (width.clamp(1, LARGEST.0), height.clamp(1, LARGEST.1));
    let mut watchers = watchers();
    watchers.all.push((number, sender));
    if !watchers.is_on {
        let camera = thread::Builder::new().name("Camera".to_owned());
        match camera.spawn(move || look(size)) {
            Ok(_) => watchers.is_on = true,
            Err(error) => {
                warn!("The camera can't be used: {error}");
                watchers.all.clear();
            }
        }
    }
    watching
}

/// Goes on until nobody looks any more.
fn look(size: (u32, u32)) {
    loop {
        // It's off when this returns. Nobody has to wait for that.
        let result = use_camera(size);
        let mut watchers = watchers();
        if let Err(failure) = result {
            watchers.tell(&Err(failure));
            watchers.all.clear();
        }
        // Somebody can have come while it was turned off.
        if watchers.all.is_empty() {
            watchers.is_on = false;
            return;
        }
    }
}

fn use_camera(size: (u32, u32)) -> Result<(), Failure> {
    let mut camera = Camera::open(size)?;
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
                // Only those hear it who have seen nothing so far.
                return Err(Failure::Busy);
            }
        }
    }
    Ok(())
}
