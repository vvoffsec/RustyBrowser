//! Asks the system where the computer is, for websites that may know it. macOS has no part in this yet:
//! it only tells programs that it knows as a bundle, and the browser can run outside of one.

use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::Duration;

use constellation::permissions::PositionWish;
use servo::{GeolocationError, GeolocationPositionData};

#[cfg(target_os = "linux")]
#[path = "position/linux.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "position/macos.rs"]
mod system;
#[cfg(windows)]
#[path = "position/windows.rs"]
mod system;

/// Without it, websites see that they can't ask.
pub const IS_THERE: bool = cfg!(any(windows, target_os = "linux"));

/// Then the system probably can't tell.
#[cfg_attr(target_os = "macos", expect(dead_code))]
const LONGEST: Duration = Duration::from_secs(30);

/// How many can wait while the system searches.
const MOST: usize = 100;

/// A thread that asks the system, so that the window never waits for it.
pub struct Finder(SyncSender<PositionWish>);

impl Finder {
    pub fn new() -> Self {
        let (sender, wishes) = sync_channel::<PositionWish>(MOST);
        thread::spawn(move || {
            while let Ok(first) = wishes.recv() {
                let mut all = vec![first];
                all.extend(wishes.try_iter());
                let position = system::find(all.iter().any(|wish| wish.is_exact));
                for wish in all {
                    wish.send(position.clone());
                }
            }
        });
        Self(sender)
    }

    pub fn find(&self, wish: PositionWish) {
        if let Err(TrySendError::Full(wish)) = self.0.try_send(wish) {
            wish.send(Err(GeolocationError::position_unavailable(
                "Too many at once",
            )));
        }
    }
}
