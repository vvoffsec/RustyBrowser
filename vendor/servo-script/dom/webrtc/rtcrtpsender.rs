/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use rustybrowser_media::calls::Sending;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_media::streams::MediaStreamType;
use servo_media::streams::registry::MediaStreamId;

use crate::dom::bindings::codegen::Bindings::MediaStreamBinding::MediaStreamMethods;
use crate::dom::bindings::codegen::Bindings::RTCPeerConnectionBinding::{
    RTCRtpCodingParameters, RTCRtpEncodingParameters,
};
use crate::dom::bindings::codegen::Bindings::RTCRtpSenderBinding::{
    RTCRtcpParameters, RTCRtpCapabilities, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpParameters,
    RTCRtpSendParameters, RTCRtpSenderMethods,
};
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::mediastream::MediaStream;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::rtcpeerconnection::RTCPeerConnection;
use crate::dom::rtcrtptransceiver::RTCRtpTransceiver;
use crate::dom::window::Window;
use crate::dom::{Promise, RootedPromise};

/// Sends a track of this page to the other side.
#[dom_struct]
pub(crate) struct RTCRtpSender {
    reflector_: Reflector,
    connection: Dom<RTCPeerConnection>,
    #[no_trace]
    kind: MediaStreamType,
    /// What the other side hears as the name of the track.
    name: String,
    track: MutNullableDom<MediaStreamTrack>,
    /// The names of the streams that the other side gets it in.
    streams: DomRefCell<Vec<String>>,
    is_active: Cell<bool>,
    /// In bits per second.
    most: Cell<Option<u32>>,
    /// By how much pictures get smaller.
    scale: Cell<f64>,
}

impl RTCRtpSender {
    pub(crate) fn new(
        cx: &mut JSContext,
        connection: &RTCPeerConnection,
        kind: MediaStreamType,
    ) -> DomRoot<Self> {
        let this = Self {
            reflector_: Reflector::new(),
            connection: Dom::from_ref(connection),
            kind,
            name: MediaStreamId::new().id().to_string(),
            track: Default::default(),
            streams: Default::default(),
            is_active: Cell::new(true),
            most: Cell::new(None),
            scale: Cell::new(1.),
        };
        reflect_dom_object(cx, Box::new(this), &*connection.global())
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn streams(&self) -> Vec<String> {
        self.streams.borrow().clone()
    }

    pub(crate) fn track(&self) -> Option<DomRoot<MediaStreamTrack>> {
        self.track.get()
    }

    pub(crate) fn set_track(&self, track: Option<&MediaStreamTrack>) {
        self.track.set(track);
    }

    pub(crate) fn set_streams<'a>(&self, streams: impl Iterator<Item = &'a MediaStream>) {
        let mut names: Vec<String> = vec![];
        for name in streams.map(|stream| stream.Id().to_string()) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        *self.streams.borrow_mut() = names;
    }

    /// None if nothing goes to the other side now.
    pub(crate) fn sending(&self) -> Option<Sending> {
        let track = self.track.get().filter(|_| self.is_active.get())?;
        Some(Sending {
            track: track.track().clone(),
            most: self.most.get(),
            scale: self.scale.get(),
        })
    }

    pub(crate) fn set_encoding(&self, encoding: &RTCRtpEncodingParameters) -> ErrorResult {
        let scale = encoding.scaleResolutionDownBy.map_or(1., |scale| *scale);
        if scale < 1. {
            return Err(Error::Range(c"Pictures can't get larger".to_owned()));
        }
        self.is_active.set(encoding.active);
        self.most.set(encoding.maxBitrate);
        self.scale.set(scale);
        Ok(())
    }
}

/// The only one of each kind, as all browsers know it.
pub(crate) fn codec(kind: MediaStreamType) -> RTCRtpCodec {
    match kind {
        MediaStreamType::Audio => RTCRtpCodec {
            mimeType: DOMString::from_static("audio/opus"),
            clockRate: 48_000,
            channels: Some(2),
            sdpFmtpLine: Some(DOMString::from_static("minptime=10;useinbandfec=1")),
        },
        MediaStreamType::Video => RTCRtpCodec {
            mimeType: DOMString::from_static("video/VP8"),
            clockRate: 90_000,
            channels: None,
            sdpFmtpLine: None,
        },
    }
}

pub(crate) fn kind_of(name: &DOMString) -> Option<MediaStreamType> {
    if *name == "audio" {
        Some(MediaStreamType::Audio)
    } else if *name == "video" {
        Some(MediaStreamType::Video)
    } else {
        None
    }
}

pub(crate) fn capabilities(kind: &DOMString) -> Option<RTCRtpCapabilities> {
    Some(RTCRtpCapabilities {
        codecs: vec![codec(kind_of(kind)?)],
        headerExtensions: vec![],
    })
}

pub(crate) fn parameters(kind: MediaStreamType) -> RTCRtpParameters {
    RTCRtpParameters {
        headerExtensions: vec![],
        rtcp: RTCRtcpParameters {
            cname: None,
            reducedSize: Some(true),
        },
        codecs: vec![RTCRtpCodecParameters {
            parent: codec(kind),
            payloadType: match kind {
                MediaStreamType::Audio => 111,
                MediaStreamType::Video => 96,
            },
        }],
    }
}

impl RTCRtpSenderMethods<crate::DomTypeHolder> for RTCRtpSender {
    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-track>
    fn GetTrack(&self) -> Option<DomRoot<MediaStreamTrack>> {
        self.track.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-getcapabilities>
    fn GetCapabilities(_: &Window, kind: DOMString) -> Option<RTCRtpCapabilities> {
        capabilities(&kind)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-getparameters>
    fn GetParameters(&self) -> RTCRtpSendParameters {
        RTCRtpSendParameters {
            parent: parameters(self.kind),
            transactionId: DOMString::from_static("0"),
            encodings: vec![RTCRtpEncodingParameters {
                parent: RTCRtpCodingParameters { rid: None },
                active: self.is_active.get(),
                maxBitrate: self.most.get(),
                scaleResolutionDownBy: (self.kind == MediaStreamType::Video)
                    .then(|| Finite::wrap(self.scale.get())),
            }],
        }
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-setparameters>
    fn SetParameters(
        &self,
        cx: &mut JSContext,
        parameters: &RTCRtpSendParameters,
    ) -> RootedPromise {
        let promise = Promise::new(cx, &self.global());
        let result = match &*parameters.encodings {
            [encoding] => self.set_encoding(encoding),
            _ => Err(Error::InvalidModification(None)),
        };
        match result {
            Ok(()) => {
                self.connection.let_flow();
                promise.resolve_native(cx, &());
            },
            Err(error) => promise.reject_error(cx, error),
        }
        promise
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-replacetrack>
    fn ReplaceTrack(&self, cx: &mut JSContext, track: Option<&MediaStreamTrack>) -> RootedPromise {
        let promise = Promise::new(cx, &self.global());
        if track.is_some_and(|track| track.ty() != self.kind) {
            let error = Error::Type(c"This track is of another kind".to_owned());
            promise.reject_error(cx, error);
        } else if self.connection.is_closed() || self.connection.has_stopped(self) {
            promise.reject_error(cx, Error::InvalidState(None));
        } else {
            self.set_track(track);
            self.connection.let_flow();
            promise.resolve_native(cx, &());
        }
        promise
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-getstats>
    fn GetStats(&self, cx: &mut JSContext) -> RootedPromise {
        let is_it = |it: &RTCRtpTransceiver| it.sender() == self;
        self.connection.count(cx, Some(&is_it))
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-setstreams>
    fn SetStreams(&self, streams: &[&MediaStream]) -> ErrorResult {
        if self.connection.is_closed() {
            return Err(Error::InvalidState(None));
        }
        self.set_streams(streams.iter().copied());
        self.connection.update_negotiation_needed();
        Ok(())
    }
}
