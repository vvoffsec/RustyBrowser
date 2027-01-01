/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::ptr;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsapi::JSObject;
use js::jsval::UndefinedValue;
use js::rust::CustomAutoRooterGuard;
use js::typedarray::{ArrayBuffer, ArrayBufferU8, ArrayBufferView};
use rustybrowser_media::calls::{ChannelConfig, Reliability};
use script_bindings::reflector::reflect_dom_object;
use servo_constellation_traits::BlobImpl;
use stylo_atoms::Atom;

use crate::dom::bindings::buffer_source::create_buffer_source;
use crate::dom::bindings::codegen::Bindings::RTCDataChannelBinding::{
    RTCDataChannelMethods, RTCDataChannelState,
};
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::blob::Blob;
use crate::dom::eventtarget::EventTarget;
use crate::dom::messageevent::MessageEvent;
use crate::dom::rtcpeerconnection::RTCPeerConnection;
use crate::realms::enter_auto_realm;

/// The longest message that other browsers take.
const LONGEST: usize = 256 * 1024;

/// Sends messages of a page to the other side of a call.
#[dom_struct]
pub(crate) struct RTCDataChannel {
    eventtarget: EventTarget,
    connection: Dom<RTCPeerConnection>,
    /// What the call knows it by.
    number: usize,
    #[no_trace]
    #[ignore_malloc_size_of = "Small"]
    config: ChannelConfig,
    /// None until both sides know each other.
    id: Cell<Option<u16>>,
    ready_state: Cell<RTCDataChannelState>,
    /// Otherwise the page gets an `ArrayBuffer`.
    wants_blobs: Cell<bool>,
    low: Cell<u32>,
}

impl RTCDataChannel {
    pub(crate) fn new(
        cx: &mut JSContext,
        connection: &RTCPeerConnection,
        number: usize,
        config: ChannelConfig,
        id: Option<u16>,
    ) -> DomRoot<RTCDataChannel> {
        let this = RTCDataChannel {
            eventtarget: EventTarget::new_inherited(),
            connection: Dom::from_ref(connection),
            number,
            config,
            id: Cell::new(id),
            ready_state: Cell::new(RTCDataChannelState::Connecting),
            wants_blobs: Cell::new(false),
            low: Cell::new(0),
        };
        reflect_dom_object(cx, Box::new(this), &*connection.global())
    }

    fn fire(&self, cx: &mut JSContext, name: &'static str) {
        (self.upcast::<EventTarget>()).fire_event(cx, Atom::from(name));
    }

    /// The other side has made it, and the page can send something at once.
    pub(crate) fn set_open(&self) {
        self.ready_state.set(RTCDataChannelState::Open);
    }

    /// Lets the page know that both sides have it.
    pub(crate) fn open(&self, cx: &mut JSContext, id: u16) {
        let state = self.ready_state.get();
        if matches!(state, RTCDataChannelState::Connecting | RTCDataChannelState::Open) {
            self.id.set(Some(id));
            self.set_open();
            self.connection
                .call()
                .set_low(self.number, self.low.get() as usize);
            self.fire(cx, "open");
        }
    }

    /// The connection was closed by this page, which doesn't have to hear of it.
    pub(crate) fn forget(&self) {
        self.ready_state.set(RTCDataChannelState::Closed);
    }

    /// Nothing more comes.
    pub(crate) fn end(&self, cx: &mut JSContext) {
        // Otherwise the other side has closed it.
        if self.ready_state.get() != RTCDataChannelState::Closing {
            self.ready_state.set(RTCDataChannelState::Closing);
            self.fire(cx, "closing");
        }
        self.ready_state.set(RTCDataChannelState::Closed);
        self.fire(cx, "close");
    }

    pub(crate) fn tell_low(&self, cx: &mut JSContext) {
        self.fire(cx, "bufferedamountlow");
    }

    pub(crate) fn hear(&self, cx: &mut JSContext, is_text: bool, data: Vec<u8>) {
        if self.ready_state.get() != RTCDataChannelState::Open {
            return;
        }
        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut message = UndefinedValue());
        if is_text {
            let text = String::from_utf8_lossy(&data);
            text.to_jsval(cx, message.handle_mut());
        } else if self.wants_blobs.get() {
            let blob = BlobImpl::new_from_bytes(data, String::new());
            Blob::new(cx, &global, blob).to_jsval(cx, message.handle_mut());
        } else {
            rooted!(&in(cx) let mut buffer = ptr::null_mut::<JSObject>());
            if create_buffer_source::<ArrayBufferU8>(cx, &data, buffer.handle_mut()).is_err() {
                return;
            }
            (*buffer).to_jsval(cx, message.handle_mut());
        }
        MessageEvent::dispatch_jsval(
            cx,
            self.upcast(),
            &global,
            message.handle(),
            Some(global.origin().immutable().ascii_serialization().as_ref()),
            None,
            vec![],
        );
    }

    fn send(&self, is_text: bool, data: &[u8]) -> ErrorResult {
        if self.ready_state.get() != RTCDataChannelState::Open {
            return Err(Error::InvalidState(None));
        }
        if data.len() > LONGEST.min(self.connection.call().longest_message()) {
            return Err(Error::Type(c"The message is too long".to_owned()));
        }
        if !self.connection.call().send(self.number, is_text, data) {
            let text = "Too many messages wait already".to_owned();
            return Err(Error::Operation(Some(text)));
        }
        Ok(())
    }
}

impl RTCDataChannelMethods<crate::DomTypeHolder> for RTCDataChannel {
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onopen
    event_handler!(open, GetOnopen, SetOnopen);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onbufferedamountlow
    event_handler!(
        bufferedamountlow,
        GetOnbufferedamountlow,
        SetOnbufferedamountlow
    );
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onerror
    event_handler!(error, GetOnerror, SetOnerror);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onclosing
    event_handler!(closing, GetOnclosing, SetOnclosing);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onclose
    event_handler!(close, GetOnclose, SetOnclose);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onmessage
    event_handler!(message, GetOnmessage, SetOnmessage);

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-label>
    fn Label(&self) -> USVString {
        self.config.label.clone().into()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-ordered>
    fn Ordered(&self) -> bool {
        self.config.ordered
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-maxpacketlifetime>
    fn GetMaxPacketLifeTime(&self) -> Option<u16> {
        match self.config.reliability {
            Reliability::MaxPacketLifetime { lifetime } => Some(lifetime),
            _ => None,
        }
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-maxretransmits>
    fn GetMaxRetransmits(&self) -> Option<u16> {
        match self.config.reliability {
            Reliability::MaxRetransmits { retransmits } => Some(retransmits),
            _ => None,
        }
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-protocol>
    fn Protocol(&self) -> USVString {
        self.config.protocol.clone().into()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-negotiated>
    fn Negotiated(&self) -> bool {
        self.config.negotiated.is_some()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-id>
    fn GetId(&self) -> Option<u16> {
        self.id.get()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-readystate>
    fn ReadyState(&self) -> RTCDataChannelState {
        self.ready_state.get()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-bufferedamount>
    fn BufferedAmount(&self) -> u32 {
        let waiting = self.connection.call().waiting(self.number);
        u32::try_from(waiting).unwrap_or(u32::MAX)
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-bufferedamountlowthreshold>
    fn BufferedAmountLowThreshold(&self) -> u32 {
        self.low.get()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-bufferedamountlowthreshold>
    fn SetBufferedAmountLowThreshold(&self, low: u32) {
        self.low.set(low);
        self.connection.call().set_low(self.number, low as usize);
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-close>
    fn Close(&self) {
        if matches!(
            self.ready_state.get(),
            RTCDataChannelState::Connecting | RTCDataChannelState::Open
        ) {
            self.ready_state.set(RTCDataChannelState::Closing);
            self.connection.call().close_channel(self.number);
        }
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-binarytype>
    fn BinaryType(&self) -> DOMString {
        DOMString::from_static(if self.wants_blobs.get() {
            "blob"
        } else {
            "arraybuffer"
        })
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-binarytype>
    fn SetBinaryType(&self, value: DOMString) -> ErrorResult {
        if value != "blob" && value != "arraybuffer" {
            return Err(Error::Syntax(None));
        }
        self.wants_blobs.set(value == "blob");
        Ok(())
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send>
    fn Send(&self, data: USVString) -> ErrorResult {
        self.send(true, data.as_bytes())
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send!overload-1>
    fn Send_(&self, data: &Blob) -> ErrorResult {
        self.send(false, &data.get_bytes().unwrap_or_default())
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send!overload-2>
    fn Send__(&self, data: CustomAutoRooterGuard<ArrayBuffer>) -> ErrorResult {
        self.send(false, &data.to_vec().unwrap_or_default())
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send!overload-3>
    fn Send___(&self, data: CustomAutoRooterGuard<ArrayBufferView>) -> ErrorResult {
        self.send(false, &data.to_vec().unwrap_or_default())
    }
}
