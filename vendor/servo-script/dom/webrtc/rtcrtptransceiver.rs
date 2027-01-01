/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use rustybrowser_media::calls::Direction;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_media::streams::MediaStreamType;

use crate::dom::bindings::codegen::Bindings::RTCRtpSenderBinding::RTCRtpCodec;
use crate::dom::bindings::codegen::Bindings::RTCRtpTransceiverBinding::{
    RTCRtpTransceiverDirection, RTCRtpTransceiverMethods,
};
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::rtcpeerconnection::RTCPeerConnection;
use crate::dom::rtcrtpreceiver::RTCRtpReceiver;
use crate::dom::rtcrtpsender::RTCRtpSender;

/// One track in each direction, which share a part of the descriptions.
#[dom_struct]
pub(crate) struct RTCRtpTransceiver {
    reflector_: Reflector,
    connection: Dom<RTCPeerConnection>,
    sender: Dom<RTCRtpSender>,
    receiver: Dom<RTCRtpReceiver>,
    /// What the page wants.
    direction: Cell<RTCRtpTransceiverDirection>,
    /// What both sides have agreed on last.
    #[no_trace]
    #[ignore_malloc_size_of = "Has no size of its own"]
    current: Cell<Option<Direction>>,
    /// The name of its part in the descriptions.
    mid: DomRefCell<Option<String>>,
    /// An offer of the other side may use it for a track of its own.
    is_from_track: bool,
    is_from_offer: bool,
    /// Both sides know of it.
    is_agreed: Cell<bool>,
    is_stopped: Cell<bool>,
}

impl RTCRtpTransceiver {
    pub(crate) fn new(
        cx: &mut JSContext,
        connection: &RTCPeerConnection,
        kind: MediaStreamType,
        direction: RTCRtpTransceiverDirection,
        is_from_track: bool,
        is_from_offer: bool,
    ) -> DomRoot<Self> {
        let global = connection.global();
        let sender = RTCRtpSender::new(cx, connection, kind);
        let receiver = RTCRtpReceiver::new(cx, connection, kind);
        let this = Self {
            reflector_: Reflector::new(),
            connection: Dom::from_ref(connection),
            sender: Dom::from_ref(&*sender),
            receiver: Dom::from_ref(&*receiver),
            direction: Cell::new(direction),
            current: Cell::new(None),
            mid: DomRefCell::new(None),
            is_from_track,
            is_from_offer,
            is_agreed: Cell::new(false),
            is_stopped: Cell::new(false),
        };
        reflect_dom_object(cx, Box::new(this), &*global)
    }

    pub(crate) fn kind(&self) -> MediaStreamType {
        self.receiver.track().ty()
    }

    pub(crate) fn sender(&self) -> &RTCRtpSender {
        &self.sender
    }

    pub(crate) fn receiver(&self) -> &RTCRtpReceiver {
        &self.receiver
    }

    pub(crate) fn mid(&self) -> Option<String> {
        self.mid.borrow().clone()
    }

    pub(crate) fn set_mid(&self, mid: Option<String>) {
        *self.mid.borrow_mut() = mid;
    }

    /// Whether an offer of the other side can use it for a new part.
    pub(crate) fn is_free_for(&self, kind: MediaStreamType) -> bool {
        self.is_from_track &&
            self.kind() == kind &&
            self.mid.borrow().is_none() &&
            self.wanted().is_some()
    }

    pub(crate) fn is_from_offer(&self) -> bool {
        self.is_from_offer
    }

    pub(crate) fn is_agreed(&self) -> bool {
        self.is_agreed.get()
    }

    pub(crate) fn agree(&self, direction: Direction) {
        self.is_agreed.set(true);
        self.current.set(Some(direction));
    }

    pub(crate) fn current(&self) -> Option<Direction> {
        self.current.get()
    }

    /// None if it's going to stop.
    pub(crate) fn wanted(&self) -> Option<Direction> {
        Some(match self.direction.get() {
            RTCRtpTransceiverDirection::Sendrecv => Direction::SendRecv,
            RTCRtpTransceiverDirection::Sendonly => Direction::SendOnly,
            RTCRtpTransceiverDirection::Recvonly => Direction::RecvOnly,
            RTCRtpTransceiverDirection::Inactive => Direction::Inactive,
            RTCRtpTransceiverDirection::Stopped => return None,
        })
    }

    pub(crate) fn want(&self, direction: Direction) {
        self.direction.set(convert(direction));
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.is_stopped.get()
    }

    /// Nothing more comes or goes, and the other side knows that too.
    pub(crate) fn end(&self) {
        self.begin_to_stop();
        self.is_stopped.set(true);
        self.current.set(None);
        self.set_mid(None);
    }

    fn begin_to_stop(&self) {
        self.direction.set(RTCRtpTransceiverDirection::Stopped);
        self.receiver.end();
    }
}

fn convert(direction: Direction) -> RTCRtpTransceiverDirection {
    match direction {
        Direction::SendRecv => RTCRtpTransceiverDirection::Sendrecv,
        Direction::SendOnly => RTCRtpTransceiverDirection::Sendonly,
        Direction::RecvOnly => RTCRtpTransceiverDirection::Recvonly,
        Direction::Inactive => RTCRtpTransceiverDirection::Inactive,
    }
}

impl RTCRtpTransceiverMethods<crate::DomTypeHolder> for RTCRtpTransceiver {
    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-mid>
    fn GetMid(&self) -> Option<DOMString> {
        self.mid().map(DOMString::from)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-direction>
    fn Direction(&self) -> RTCRtpTransceiverDirection {
        self.direction.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-direction>
    fn SetDirection(&self, direction: RTCRtpTransceiverDirection) -> ErrorResult {
        if self.connection.is_closed() || self.wanted().is_none() {
            return Err(Error::InvalidState(None));
        }
        if direction == RTCRtpTransceiverDirection::Stopped {
            return Err(Error::Type(c"There is a function for that".to_owned()));
        }
        if self.direction.replace(direction) != direction {
            self.connection.update_negotiation_needed();
        }
        Ok(())
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-currentdirection>
    fn GetCurrentDirection(&self) -> Option<RTCRtpTransceiverDirection> {
        if self.is_stopped() {
            return Some(RTCRtpTransceiverDirection::Stopped);
        }
        self.current.get().map(convert)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-sender>
    fn Sender(&self) -> DomRoot<RTCRtpSender> {
        DomRoot::from_ref(&*self.sender)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-receiver>
    fn Receiver(&self) -> DomRoot<RTCRtpReceiver> {
        DomRoot::from_ref(&*self.receiver)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-stop>
    fn Stop(&self) -> ErrorResult {
        if self.connection.is_closed() {
            return Err(Error::InvalidState(None));
        }
        if self.wanted().is_some() {
            self.begin_to_stop();
            self.connection.update_negotiation_needed();
        }
        Ok(())
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcrtptransceiver-setcodecpreferences>
    fn SetCodecPreferences(&self, _: Vec<RTCRtpCodec>) {}
}
