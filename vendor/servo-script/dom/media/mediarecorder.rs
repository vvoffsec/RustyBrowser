/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::time::Duration;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use rustybrowser_media::recorder::{Part, Rates, Recording, can_make};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_constellation_traits::BlobImpl;
use servo_media::streams::MediaStreamType;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaRecorderBinding::{
    MediaRecorderMethods, MediaRecorderOptions, RecordingState,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::blob::Blob;
use crate::dom::blobevent::BlobEvent;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::mediastream::MediaStream;
use crate::dom::sourcebufferlist::queue_event;
use crate::dom::window::Window;

/// <https://w3c.github.io/mediacapture-record/#mediarecorder-api>
#[dom_struct]
pub(crate) struct MediaRecorder {
    eventtarget: EventTarget,
    stream: Dom<MediaStream>,
    kind: DomRefCell<String>,
    state: Cell<RecordingState>,
    #[ignore_malloc_size_of = "Belongs to the encoder"]
    #[no_trace]
    rates: Rates,
    /// None while it's inactive.
    #[ignore_malloc_size_of = "Belongs to the encoder"]
    #[no_trace]
    recording: RefCell<Option<Recording>>,
    /// How many recordings have begun. What is left of an earlier one doesn't change the state.
    number: Cell<u32>,
}

fn has(stream: &MediaStream, kind: MediaStreamType) -> bool {
    stream.get_tracks().iter().any(|track| track.ty() == kind)
}

fn has_pictures(stream: &MediaStream, kind: &str) -> bool {
    let is_only_sound = kind.trim().to_ascii_lowercase().starts_with("audio/");
    !is_only_sound && has(stream, MediaStreamType::Video)
}

impl MediaRecorder {
    fn check_active(&self) -> ErrorResult {
        if self.state.get() == RecordingState::Inactive {
            return Err(Error::InvalidState(Some("Nothing is recorded".into())));
        }
        Ok(())
    }

    fn end(&self) {
        self.state.set(RecordingState::Inactive);
        self.recording.take();
    }

    fn give(&self, cx: &mut JSContext, part: Part, number: u32) {
        let target = self.upcast::<EventTarget>();
        let is_over = part.is_last && number == self.number.get();
        if is_over {
            self.end();
        }
        if part.is_broken {
            target.fire_event(cx, Atom::from("error"));
        }
        let global = self.global();
        let kind = self.kind.borrow().clone();
        let blob = Blob::new(cx, &global, BlobImpl::new_from_bytes(part.data, kind));
        let start = Finite::wrap(part.start.as_secs_f64() * 1000.);
        let name = Atom::from("dataavailable");
        let event = BlobEvent::new(cx, global.as_window(), None, name, &blob, start);
        event.upcast::<Event>().fire(cx, target);
        if part.is_last {
            target.fire_event(cx, Atom::from("stop"));
        }
    }
}

impl MediaRecorderMethods<crate::DomTypeHolder> for MediaRecorder {
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-mediarecorder>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        stream: &MediaStream,
        options: &MediaRecorderOptions,
    ) -> Fallible<DomRoot<MediaRecorder>> {
        let kind = options.mimeType.str().to_owned();
        if !can_make(&kind) {
            return Err(Error::NotSupported(Some("This type can't be recorded".into())));
        }
        // If there are pictures, nearly all of it is for them.
        let (all, has_pictures) = (options.bitsPerSecond, has_pictures(stream, &kind));
        let sound = options.audioBitsPerSecond.or(all.filter(|_| !has_pictures));
        let pictures = options.videoBitsPerSecond.or(all);
        let recorder = MediaRecorder {
            eventtarget: EventTarget::new_inherited(),
            stream: Dom::from_ref(stream),
            kind: DomRefCell::new(kind),
            state: Cell::new(RecordingState::Inactive),
            rates: Rates::new(sound, pictures),
            recording: RefCell::new(None),
            number: Cell::new(0),
        };
        Ok(reflect_dom_object_with_proto(cx, Box::new(recorder), window, proto))
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-istypesupported>
    fn IsTypeSupported(_: &Window, kind: DOMString) -> bool {
        can_make(&kind.str())
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-start>
    fn Start(&self, slice: Option<u32>) -> ErrorResult {
        if self.state.get() != RecordingState::Inactive {
            return Err(Error::InvalidState(Some("It records already".into())));
        }
        let has_pictures = has_pictures(&self.stream, &self.kind.borrow());
        let tracks = self.stream.get_tracks();
        let tracks: Vec<_> = tracks
            .iter()
            .filter(|track| has_pictures || track.ty() == MediaStreamType::Audio)
            .map(|track| track.track().clone())
            .collect();
        let number = self.number.get().wrapping_add(1);
        let this = Trusted::new(self);
        let tasks = self.global().task_manager().media_element_task_source().to_sendable();
        let give = move |part: Option<Part>| {
            if let Some(part) = part {
                let this = this.clone();
                tasks.queue(task!(give_recording: move |cx| {
                    this.root().give(cx, part, number);
                }));
            }
            // Once the page is gone, nobody would stop it.
            !tasks.canceller.cancelled()
        };
        let slice = slice.map(|slice| Duration::from_millis(slice.into()));
        let recording = Recording::start(tracks, self.rates, slice, give);
        let recording = recording.ok_or(Error::NotSupported(Some(
            "The stream has nothing that can be recorded".into(),
        )))?;
        *self.kind.borrow_mut() = match (has_pictures, has(&self.stream, MediaStreamType::Audio)) {
            (true, true) => "video/webm;codecs=vp8,opus",
            (true, false) => "video/webm;codecs=vp8",
            (false, _) => "audio/webm;codecs=opus",
        }
        .to_owned();
        self.number.set(number);
        self.state.set(RecordingState::Recording);
        *self.recording.borrow_mut() = Some(recording);
        queue_event(self.upcast(), "start");
        Ok(())
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-stop>
    fn Stop(&self) {
        self.end();
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-pause>
    fn Pause(&self) -> ErrorResult {
        self.check_active()?;
        if self.state.replace(RecordingState::Paused) != RecordingState::Paused {
            self.recording.borrow().iter().for_each(Recording::pause);
            queue_event(self.upcast(), "pause");
        }
        Ok(())
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-resume>
    fn Resume(&self) -> ErrorResult {
        self.check_active()?;
        if self.state.replace(RecordingState::Recording) != RecordingState::Recording {
            self.recording.borrow().iter().for_each(Recording::resume);
            queue_event(self.upcast(), "resume");
        }
        Ok(())
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-requestdata>
    fn RequestData(&self) -> ErrorResult {
        self.check_active()?;
        self.recording.borrow().iter().for_each(Recording::ask_for_part);
        Ok(())
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-stream>
    fn Stream(&self) -> DomRoot<MediaStream> {
        DomRoot::from_ref(&*self.stream)
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-mimetype>
    fn MimeType(&self) -> DOMString {
        self.kind.borrow().as_str().into()
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-state>
    fn State(&self) -> RecordingState {
        self.state.get()
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-videobitspersecond>
    fn VideoBitsPerSecond(&self) -> u32 {
        self.rates.pictures
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-audiobitspersecond>
    fn AudioBitsPerSecond(&self) -> u32 {
        self.rates.sound
    }

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onstart
    event_handler!(start, GetOnstart, SetOnstart);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onstop
    event_handler!(stop, GetOnstop, SetOnstop);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-ondataavailable
    event_handler!(dataavailable, GetOndataavailable, SetOndataavailable);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onpause
    event_handler!(pause, GetOnpause, SetOnpause);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onresume
    event_handler!(resume, GetOnresume, SetOnresume);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onerror
    event_handler!(error, GetOnerror, SetOnerror);
}
