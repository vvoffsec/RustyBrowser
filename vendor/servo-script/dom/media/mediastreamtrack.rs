/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use rustybrowser_media::live::Track;
use rustybrowser_media::sounds::RATE;
use script_bindings::reflector::reflect_dom_object;
use servo_media::streams::MediaStreamType;
use servo_media::streams::registry::MediaStreamId;
use stylo_atoms::{Atom, atom};

use crate::dom::bindings::codegen::Bindings::MediaDevicesBinding::MediaTrackConstraints;
use crate::dom::bindings::codegen::Bindings::MediaStreamTrackBinding::{
    MediaStreamTrackMethods, MediaStreamTrackState, MediaTrackSettings,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct MediaStreamTrack {
    eventtarget: EventTarget,
    #[no_trace]
    #[ignore_malloc_size_of = "Only says where sound and pictures go"]
    track: Arc<Track>,
    /// The name of its device. Empty if it isn't from one.
    label: &'static str,
    /// The page did it. Otherwise it hears of the end.
    was_stopped: Cell<bool>,
    /// Nothing comes from the other side of a call now.
    is_muted: Cell<bool>,
}

impl MediaStreamTrack {
    fn new_inherited(track: Arc<Track>, label: &'static str) -> MediaStreamTrack {
        MediaStreamTrack {
            eventtarget: EventTarget::new_inherited(),
            track,
            label,
            was_stopped: Cell::new(false),
            is_muted: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        track: Arc<Track>,
        label: &'static str,
    ) -> DomRoot<MediaStreamTrack> {
        let source = track.source();
        let this = reflect_dom_object(
            cx,
            Box::new(MediaStreamTrack::new_inherited(track, label)),
            global,
        );
        // The browser process ends what comes from a device when the page is left, so this can't keep
        // the track forever.
        if let Some(source) = source.filter(|_| !label.is_empty()) {
            source.on_end(this.to_tell_end());
        }
        this
    }

    /// Lets the page know that nothing more comes, unless it has stopped the track itself.
    pub(crate) fn to_tell_end(&self) -> impl FnOnce() + Send + 'static {
        let trusted = Trusted::new(self);
        let tasks = self
            .global()
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        move || {
            tasks.queue(task!(end_track: move |cx| {
                let this = trusted.root();
                if !this.was_stopped.get() {
                    this.upcast::<EventTarget>().fire_event(cx, atom!("ended"));
                }
            }));
        }
    }

    pub(crate) fn id(&self) -> MediaStreamId {
        self.track.id()
    }

    pub(crate) fn ty(&self) -> MediaStreamType {
        self.track.kind()
    }

    /// Returns whether that's new.
    pub(crate) fn set_muted(&self, is_muted: bool) -> bool {
        self.is_muted.replace(is_muted) != is_muted
    }

    /// Lets the page know too.
    pub(crate) fn mute(&self, cx: &mut JSContext, is_muted: bool) {
        if self.set_muted(is_muted) && !self.track.has_stopped() {
            let name = if is_muted { "mute" } else { "unmute" };
            (self.upcast::<EventTarget>()).fire_event(cx, Atom::from(name));
        }
    }

    pub(crate) fn track(&self) -> &Arc<Track> {
        &self.track
    }
}

impl MediaStreamTrackMethods<crate::DomTypeHolder> for MediaStreamTrack {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-kind>
    fn Kind(&self) -> DOMString {
        match self.ty() {
            MediaStreamType::Video => DOMString::from_static("video"),
            MediaStreamType::Audio => DOMString::from_static("audio"),
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-id>
    fn Id(&self) -> DOMString {
        self.id().id().to_string().into()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-label>
    fn Label(&self) -> DOMString {
        DOMString::from_static(self.label)
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-enabled>
    fn Enabled(&self) -> bool {
        self.track.is_enabled()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-enabled>
    fn SetEnabled(&self, is_enabled: bool) {
        self.track.enable(is_enabled);
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-muted>
    fn Muted(&self) -> bool {
        self.is_muted.get()
    }

    // https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-onmute
    event_handler!(mute, GetOnmute, SetOnmute);

    // https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-onunmute
    event_handler!(unmute, GetOnunmute, SetOnunmute);

    // https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-onended
    event_handler!(ended, GetOnended, SetOnended);

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-readystate>
    fn ReadyState(&self) -> MediaStreamTrackState {
        if self.track.has_stopped() {
            MediaStreamTrackState::Ended
        } else {
            MediaStreamTrackState::Live
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-clone>
    fn Clone(&self, cx: &mut JSContext) -> DomRoot<MediaStreamTrack> {
        MediaStreamTrack::new(cx, &self.global(), self.track.fork(), self.label)
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-stop>
    fn Stop(&self) {
        self.was_stopped.set(true);
        self.track.stop();
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-constrainablepattern-getconstraints>
    fn GetConstraints(&self) -> MediaTrackConstraints {
        MediaTrackConstraints::empty()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-constrainablepattern-getsettings>
    fn GetSettings(&self) -> MediaTrackSettings {
        let mut settings = MediaTrackSettings::empty();
        if !self.label.is_empty() {
            settings.deviceId = Some(DOMString::from_static("default"));
            settings.groupId = Some(DOMString::new());
        }
        if self.ty() == MediaStreamType::Audio {
            settings.sampleRate = Some(RATE);
            settings.channelCount = Some(1);
        } else if let Some((width, height)) = self.track.size() {
            settings.width = Some(width);
            settings.height = Some(height);
        }
        settings
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-constrainablepattern-applyconstraints>
    fn ApplyConstraints(&self, cx: &mut CurrentRealm, _: &MediaTrackConstraints) -> RootedPromise {
        // All of them are only wishes, and a device stays as it began.
        let promise = Promise::new_in_realm(cx);
        promise.resolve_native(cx, &());
        promise
    }
}
