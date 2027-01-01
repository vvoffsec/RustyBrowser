/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use rustybrowser_media::live::{Source, Track};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_media::streams::MediaStreamType;

use crate::dom::bindings::codegen::Bindings::RTCRtpReceiverBinding::{
    RTCRtpReceiveParameters, RTCRtpReceiverMethods,
};
use crate::dom::bindings::codegen::Bindings::RTCRtpSenderBinding::RTCRtpCapabilities;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::mediastream::MediaStream;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::promise::RootedPromise;
use crate::dom::rtcpeerconnection::RTCPeerConnection;
use crate::dom::rtcrtpsender::{capabilities, parameters};
use crate::dom::rtcrtptransceiver::RTCRtpTransceiver;
use crate::dom::window::Window;

/// Gives what the other side sends to a track of this page.
#[dom_struct]
pub(crate) struct RTCRtpReceiver {
    reflector_: Reflector,
    connection: Dom<RTCPeerConnection>,
    track: Dom<MediaStreamTrack>,
    #[no_trace]
    #[ignore_malloc_size_of = "Only says where sound and pictures go"]
    source: Arc<Source>,
    /// Those of the other side that the track belongs to. None if it doesn't send the track now.
    streams: DomRefCell<Option<Vec<Dom<MediaStream>>>>,
}

impl RTCRtpReceiver {
    pub(crate) fn new(
        cx: &mut JSContext,
        connection: &RTCPeerConnection,
        kind: MediaStreamType,
    ) -> DomRoot<Self> {
        let global = &*connection.global();
        let source = Source::new(kind);
        let track = MediaStreamTrack::new(cx, global, Track::new(&source), "");
        track.set_muted(true);
        let this = Self {
            reflector_: Reflector::new(),
            connection: Dom::from_ref(connection),
            track: Dom::from_ref(&*track),
            source,
            streams: DomRefCell::new(None),
        };
        reflect_dom_object(cx, Box::new(this), global)
    }

    pub(crate) fn track(&self) -> &MediaStreamTrack {
        &self.track
    }

    pub(crate) fn source(&self) -> &Arc<Source> {
        &self.source
    }

    /// Returns what it was before.
    pub(crate) fn set_streams(
        &self,
        streams: Option<&[DomRoot<MediaStream>]>,
    ) -> Option<Vec<DomRoot<MediaStream>>> {
        let new = streams.map(|streams| streams.iter().map(|it| Dom::from_ref(&**it)).collect());
        let old = self.streams.borrow().as_ref().map(|streams| {
            let streams = streams.iter();
            streams.map(|it| DomRoot::from_ref(&**it)).collect()
        });
        *self.streams.borrow_mut() = new;
        old
    }

    pub(crate) fn end(&self) {
        if !self.source.has_ended() {
            self.source.end();
            self.track.to_tell_end()();
        }
    }
}

impl RTCRtpReceiverMethods<crate::DomTypeHolder> for RTCRtpReceiver {
    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpreceiver-track>
    fn Track(&self) -> DomRoot<MediaStreamTrack> {
        DomRoot::from_ref(&*self.track)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpreceiver-getcapabilities>
    fn GetCapabilities(_: &Window, kind: DOMString) -> Option<RTCRtpCapabilities> {
        capabilities(&kind)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpreceiver-getstats>
    fn GetStats(&self, cx: &mut JSContext) -> RootedPromise {
        let is_it = |it: &RTCRtpTransceiver| it.receiver() == self;
        self.connection.count(cx, Some(&is_it))
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpreceiver-getparameters>
    fn GetParameters(&self) -> RTCRtpReceiveParameters {
        RTCRtpReceiveParameters {
            parent: parameters(self.track.ty()),
        }
    }
}
