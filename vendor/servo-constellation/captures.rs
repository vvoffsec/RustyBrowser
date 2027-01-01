/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which pages use the camera and the microphone now. Each of them has to be shown in a tab and allowed to, from the
//! start to the end. The page only gets pictures and samples, and has no say in any of this.

use std::any::Any;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustybrowser_media::camera;
use rustybrowser_media::microphone::{self, Failure, Heard};
use rustybrowser_media::sounds::Tap;
use servo_base::generic_channel::{self, GenericSender, GenericSharedMemory};
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::{CaptureError, Captured, Device, Permission};

use crate::slot::Slot;

/// For one tab at once.
const MOST: usize = 16;
/// How long a page can take for one picture.
const PATIENCE: Duration = Duration::from_secs(10);

/// A capture has begun or ended.
pub static CHANGED: Slot<()> = Slot::new();

pub(crate) struct Capture {
    number: u64,
    pub(crate) tab: WebViewId,
    pub(crate) page: PipelineId,
    pub(crate) origin: String,
    pub(crate) permission: Permission,
    /// Dropping it turns the device off. None until it's on.
    device: Option<Box<dyn Any + Send>>,
}

static CAPTURES: Mutex<Vec<Capture>> = Mutex::new(Vec::new());

fn captures() -> MutexGuard<'static, Vec<Capture>> {
    CAPTURES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the pages in this tab use now.
pub fn of(tab: WebViewId) -> BTreeSet<Permission> {
    let used = by_website(tab).into_iter();
    used.map(|(_, permission)| permission).collect()
}

/// The same with the origins of these pages.
pub(crate) fn by_website(tab: WebViewId) -> BTreeSet<(String, Permission)> {
    let captures = captures();
    let captures = captures.iter().filter(|capture| capture.tab == tab);
    let captures = captures.map(|capture| (capture.origin.clone(), capture.permission));
    captures.collect()
}

/// Ends all that don't fit any more. The page hears that it has ended, but not why.
pub(crate) fn keep(mut is_fit: impl FnMut(&Capture) -> bool) {
    let ended: Vec<_> = captures().extract_if(.., |it| !is_fit(it)).collect();
    if !ended.is_empty() {
        CHANGED.put(());
    }
}

/// Begins one for a page that may do it. `process` is the number of its sounds.
pub(crate) fn begin(
    tab: WebViewId,
    page: PipelineId,
    process: Option<u64>,
    origin: String,
    device: Device,
    sender: GenericSender<Captured>,
) {
    static NUMBERS: AtomicU64 = AtomicU64::new(0);
    let number = NUMBERS.fetch_add(1, Ordering::Relaxed);
    {
        let mut captures = captures();
        if captures.iter().filter(|capture| capture.tab == tab).count() >= MOST {
            return fail(&sender, CaptureError::Busy);
        }
        captures.push(Capture {
            number,
            tab,
            page,
            origin,
            permission: device.permission(),
            device: None,
        });
    }
    CHANGED.put(());
    let to_page = sender.clone();
    let end = move |failure| {
        keep(|capture| capture.number != number);
        match failure {
            Some(Failure::Missing) => fail(&sender, CaptureError::Missing),
            Some(Failure::Busy) => fail(&sender, CaptureError::Busy),
            None => {}
        }
    };
    let device: Box<dyn Any + Send> = match device {
        Device::Microphone => {
            let tap = process.map(Tap::new);
            let take = move |heard| {
                let message = match heard {
                    Heard::Started => Captured::Started,
                    Heard::Samples(heard) => Captured::Sound {
                        played: tap
                            .as_ref()
                            .map_or_else(Vec::new, |tap| tap.take(heard.len())),
                        heard,
                    },
                };
                to_page.send(message).is_ok()
            };
            Box::new(microphone::listen(take, end))
        }
        Device::Camera(width, height) => {
            let mut has_started = false;
            let take = move |picture: &camera::Picture| {
                let is_new = !std::mem::replace(&mut has_started, true);
                if is_new && to_page.send(Captured::Started).is_err() {
                    return false;
                }
                // So that no more than one waits for a page that doesn't take them.
                let Some((taken, answer)) = generic_channel::channel() else {
                    return false;
                };
                let message = Captured::Picture {
                    width: picture.width,
                    height: picture.height,
                    pixels: GenericSharedMemory::from_bytes(&picture.pixels),
                    taken,
                };
                to_page.send(message).is_ok() && answer.try_recv_timeout(PATIENCE).is_ok()
            };
            Box::new(camera::watch((width, height), take, end))
        }
    };
    // If it's gone already, this turns it off.
    let mut captures = captures();
    if let Some(capture) = captures.iter_mut().find(|it| it.number == number) {
        capture.device = Some(device);
    }
}

pub(crate) fn fail(sender: &GenericSender<Captured>, error: CaptureError) {
    let _ = sender.send(Captured::Failed(error));
}
