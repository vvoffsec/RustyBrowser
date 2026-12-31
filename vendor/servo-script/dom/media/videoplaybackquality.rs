/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::atomic::Ordering;

use dom_struct::dom_struct;
use js::context::JSContext;
use rustybrowser_media::player::Counts;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::PerformanceBinding::PerformanceMethods;
use crate::dom::bindings::codegen::Bindings::VideoPlaybackQualityBinding::VideoPlaybackQualityMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::window::Window;

/// <https://w3c.github.io/media-playback-quality/#videoplaybackquality-interface>
#[dom_struct]
pub(crate) struct VideoPlaybackQuality {
    reflector_: Reflector,
    creation_time: Finite<f64>,
    dropped: u32,
    all: u32,
}

impl VideoPlaybackQuality {
    pub(crate) fn new(cx: &mut JSContext, window: &Window, counts: &Counts) -> DomRoot<Self> {
        let dropped = counts.dropped.load(Ordering::Relaxed);
        let quality = Self {
            reflector_: Reflector::new(),
            creation_time: window.Performance(cx).Now(),
            dropped,
            all: counts.all.load(Ordering::Relaxed).max(dropped),
        };
        reflect_dom_object(cx, Box::new(quality), window)
    }
}

impl VideoPlaybackQualityMethods<crate::DomTypeHolder> for VideoPlaybackQuality {
    fn CreationTime(&self) -> Finite<f64> {
        self.creation_time
    }

    fn DroppedVideoFrames(&self) -> u32 {
        self.dropped
    }

    fn TotalVideoFrames(&self) -> u32 {
        self.all
    }

    fn CorruptedVideoFrames(&self) -> u32 {
        0
    }
}
