/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Draws the canvases of a page process in that process.
//!
//! Servo draws all canvases in one thread of the browser process, which every page can send
//! drawing commands to. In the page process there's nothing to check: a page only reaches its own
//! canvases, the sandbox applies to them, and what goes wrong while drawing only harms that page.

use std::cell::RefCell;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Sender, unbounded};
use log::warn;
use paint_api::CrossProcessPaintApi;
use parking_lot::Mutex;
use profile_traits::mem::{ProfilerChan, ProfilerMsg};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_canvas::canvas_paint_thread::CanvasPaintThread;
use servo_canvas_traits::ConstellationCanvasMsg;
use servo_canvas_traits::canvas::CanvasMsg;
use servo_constellation_traits::ScriptToConstellationMessage;

/// How long a page process waits at its end for a drawing that isn't finished.
const LONGEST_WAIT: Duration = Duration::from_secs(1);

/// The browser sends this to a new page process, which draws canvases with it until it ends.
#[derive(Deserialize, Serialize)]
pub struct Canvases {
    /// Empty once [`Self::start`] was called.
    requests: RefCell<Option<GenericReceiver<ScriptToConstellationMessage>>>,
    /// Empty until the first canvas is made.
    #[serde(skip)]
    canvas_thread: Arc<Mutex<Option<CanvasThread>>>,
}

struct CanvasThread {
    create: Sender<ConstellationCanvasMsg>,
    draw: GenericSender<CanvasMsg>,
    /// What the thread tells the memory profiler. The real profiler can't have a reporter with the
    /// same name from every process, and RustyBrowser doesn't use its reports.
    reports: GenericReceiver<ProfilerMsg>,
}

impl Canvases {
    /// The checkpoint sends the page's requests for new canvases to the sender.
    pub(crate) fn new() -> Option<(GenericSender<ScriptToConstellationMessage>, Self)> {
        let (sender, requests) = generic_channel::channel()?;
        let canvases = Self {
            requests: RefCell::new(Some(requests)),
            canvas_thread: Default::default(),
        };
        Some((sender, canvases))
    }

    /// Waits for requests in a thread of its own. Only for the page process.
    pub(crate) fn start(&self, paint_api: CrossProcessPaintApi) {
        let Some(requests) = self.requests.take() else {
            return;
        };
        let canvas_thread = self.canvas_thread.clone();
        let result = thread::Builder::new()
            .name("NewCanvases".to_owned())
            .spawn(move || {
                while let Ok(request) = requests.recv() {
                    let ScriptToConstellationMessage::CreateCanvasPaintThread(size, answer) =
                        request
                    else {
                        continue;
                    };
                    let mut canvas_thread = canvas_thread.lock();
                    if canvas_thread.is_none() {
                        *canvas_thread = CanvasThread::start(paint_api.clone());
                    }
                    let canvas = canvas_thread.as_ref().and_then(|canvas_thread| {
                        let (sender, id) = unbounded();
                        canvas_thread
                            .create
                            .send(ConstellationCanvasMsg::Create { sender, size })
                            .ok()?;
                        Some((canvas_thread.draw.clone(), id.recv().ok()??))
                    });
                    let _ = answer.send(canvas);
                }
            });
        if let Err(error) = result {
            warn!("Canvases can't be used: {error}");
        }
    }
}

impl CanvasThread {
    fn start(paint_api: CrossProcessPaintApi) -> Option<Self> {
        let (profiler, reports) = generic_channel::channel()?;
        let (create, draw) = CanvasPaintThread::start(paint_api, ProfilerChan(profiler));
        Some(Self {
            create,
            draw,
            reports,
        })
    }
}

impl Drop for Canvases {
    /// Waits until the canvases are gone, because the browser keeps their pictures until it's told
    /// that nothing shows them any more.
    fn drop(&mut self) {
        let Some(canvas_thread) = self.canvas_thread.lock().take() else {
            return;
        };
        let (sender, _exited) = unbounded();
        let _ = canvas_thread
            .create
            .send(ConstellationCanvasMsg::Exit(sender));
        // The thread's last message to the profiler comes after it dropped the canvases.
        while let Ok(ProfilerMsg::RegisterReporter(..)) =
            canvas_thread.reports.try_recv_timeout(LONGEST_WAIT)
        {}
    }
}
