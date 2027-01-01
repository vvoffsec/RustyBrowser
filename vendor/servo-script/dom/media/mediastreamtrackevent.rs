/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::Event_Binding::EventMethods;
use crate::dom::bindings::codegen::Bindings::MediaStreamTrackEventBinding::{
    MediaStreamTrackEventInit, MediaStreamTrackEventMethods,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::window::Window;

/// <https://w3c.github.io/mediacapture-main/#mediastreamtrackevent>
#[dom_struct]
pub(crate) struct MediaStreamTrackEvent {
    event: Event,
    track: Dom<MediaStreamTrack>,
}

impl MediaStreamTrackEvent {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        name: Atom,
        track: &MediaStreamTrack,
    ) -> DomRoot<MediaStreamTrackEvent> {
        let event = MediaStreamTrackEvent {
            event: Event::new_inherited(),
            track: Dom::from_ref(track),
        };
        let event = reflect_dom_object_with_proto(cx, Box::new(event), window, proto);
        event.upcast::<Event>().init_event(name, false, false);
        event
    }
}

impl MediaStreamTrackEventMethods<crate::DomTypeHolder> for MediaStreamTrackEvent {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrackevent-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        name: DOMString,
        init: &MediaStreamTrackEventInit,
    ) -> DomRoot<MediaStreamTrackEvent> {
        let name = Atom::from(name);
        let this = Self::new(cx, window, proto, name.clone(), &init.track);
        let event = this.upcast::<Event>();
        event.init_event(name, init.parent.bubbles, init.parent.cancelable);
        this
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrackevent-track>
    fn Track(&self) -> DomRoot<MediaStreamTrack> {
        DomRoot::from_ref(&*self.track)
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
