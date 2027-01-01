/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::MutableHandleValue;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::Event_Binding::EventMethods;
use crate::dom::bindings::codegen::Bindings::RTCRtpReceiverBinding::RTCRtpReceiverMethods;
use crate::dom::bindings::codegen::Bindings::RTCTrackEventBinding::{
    RTCTrackEventInit, RTCTrackEventMethods,
};
use crate::dom::bindings::frozenarray::CachedFrozenArray;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::mediastream::MediaStream;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::rtcrtpreceiver::RTCRtpReceiver;
use crate::dom::rtcrtptransceiver::RTCRtpTransceiver;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct RTCTrackEvent {
    event: Event,
    receiver: Dom<RTCRtpReceiver>,
    track: Dom<MediaStreamTrack>,
    streams: Vec<Dom<MediaStream>>,
    #[ignore_malloc_size_of = "mozjs"]
    frozen_streams: CachedFrozenArray,
    transceiver: Dom<RTCRtpTransceiver>,
}

impl RTCTrackEvent {
    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        (receiver, track): (&RTCRtpReceiver, &MediaStreamTrack),
        streams: &[DomRoot<MediaStream>],
        transceiver: &RTCRtpTransceiver,
    ) -> DomRoot<Self> {
        let this = Self {
            event: Event::new_inherited(),
            receiver: Dom::from_ref(receiver),
            track: Dom::from_ref(track),
            streams: streams.iter().map(|it| Dom::from_ref(&**it)).collect(),
            frozen_streams: CachedFrozenArray::new(),
            transceiver: Dom::from_ref(transceiver),
        };
        reflect_dom_object_with_proto(cx, Box::new(this), window, proto)
    }

    /// The other side sends a track now.
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        transceiver: &RTCRtpTransceiver,
        streams: &[DomRoot<MediaStream>],
    ) -> DomRoot<Self> {
        let receiver = transceiver.receiver();
        let receiver = (receiver, &*receiver.Track());
        let this = Self::new_with_proto(cx, window, None, receiver, streams, transceiver);
        (this.upcast::<Event>()).init_event(atom!("track"), false, false);
        this
    }
}

impl RTCTrackEventMethods<crate::DomTypeHolder> for RTCTrackEvent {
    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &RTCTrackEventInit,
    ) -> DomRoot<RTCTrackEvent> {
        let receiver = (&*init.receiver, &*init.track);
        let streams = init.streams.iter().map(|it| DomRoot::from_ref(&**it));
        let streams: Vec<_> = streams.collect();
        let transceiver = &init.transceiver;
        let this = Self::new_with_proto(cx, window, proto, receiver, &streams, transceiver);
        let (bubbles, cancelable) = (init.parent.bubbles, init.parent.cancelable);
        (this.upcast::<Event>()).init_event(Atom::from(type_), bubbles, cancelable);
        this
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-receiver>
    fn Receiver(&self) -> DomRoot<RTCRtpReceiver> {
        DomRoot::from_ref(&*self.receiver)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-track>
    fn Track(&self) -> DomRoot<MediaStreamTrack> {
        DomRoot::from_ref(&*self.track)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-streams>
    fn Streams(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        let streams = || self.streams.iter().map(|it| DomRoot::from_ref(&**it)).collect();
        self.frozen_streams.get_or_init(cx, streams, retval);
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-transceiver>
    fn Transceiver(&self) -> DomRoot<RTCRtpTransceiver> {
        DomRoot::from_ref(&*self.transceiver)
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
