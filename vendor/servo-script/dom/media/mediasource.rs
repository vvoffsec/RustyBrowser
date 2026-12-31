/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use rustybrowser_media::buffers::{self, Buffers};
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::SupportsMediaType;
use servo_media::player::metadata::Metadata;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, ReadyState,
};
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::SourceBufferMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::htmlmediaelement::HTMLMediaElement;
use crate::dom::sourcebuffer::SourceBuffer;
use crate::dom::sourcebufferlist::{SourceBufferList, queue_event};
use crate::dom::window::Window;

/// <https://www.w3.org/TR/media-source-2/#mediasource>
#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    ready_state: Cell<ReadyState>,
    source_buffers: Dom<SourceBufferList>,
    active_source_buffers: Dom<SourceBufferList>,
    /// What the page added. The player reads it. Each use by an element starts with new ones.
    #[ignore_malloc_size_of = "The player counts it"]
    #[no_trace]
    buffers: RefCell<Buffers>,
    media_element: MutNullableDom<HTMLMediaElement>,
}

impl MediaSource {
    pub(crate) fn buffers(&self) -> Buffers {
        self.buffers.borrow().clone()
    }

    pub(crate) fn media_element(&self) -> Option<DomRoot<HTMLMediaElement>> {
        self.media_element.get()
    }

    /// <https://www.w3.org/TR/media-source-2/#mediasource-attach>
    ///
    /// Returns `None` if this is already in use.
    pub(crate) fn attach(&self, element: &HTMLMediaElement) -> Option<Buffers> {
        if self.ready_state.get() != ReadyState::Closed {
            return None;
        }
        self.buffers.replace(Buffers::default());
        self.media_element.set(Some(element));
        self.ready_state.set(ReadyState::Open);
        queue_event(self.upcast(), "sourceopen");
        Some(self.buffers())
    }

    /// <https://www.w3.org/TR/media-source-2/#mediasource-detach>
    pub(crate) fn detach(&self) {
        // Step 3. Set the readyState attribute to "closed".
        self.ready_state.set(ReadyState::Closed);

        // Step 4. Update duration to NaN.
        self.buffers.replace(Buffers::default());

        // Step 5. Remove all the SourceBuffer objects from activeSourceBuffers.
        // Step 6. Queue a task to fire an event named removesourcebuffer at activeSourceBuffers.
        self.active_source_buffers.clear();

        // Step 7. Remove all the SourceBuffer objects from sourceBuffers.
        // Step 8. Queue a task to fire an event named removesourcebuffer at sourceBuffers.
        for buffer in self.source_buffers.items() {
            buffer.detach();
        }
        self.source_buffers.clear();

        self.media_element.set(None);

        // Step 9. Queue a task to fire an event named sourceclose at the MediaSource.
        queue_event(self.upcast(), "sourceclose");
    }

    pub(crate) fn is_open(&self) -> bool {
        self.ready_state.get() == ReadyState::Open
    }

    /// If the readyState attribute is in the "ended" state, sets it to "open" and queues a task to
    /// fire an event named sourceopen.
    pub(crate) fn reopen(&self) {
        if self.ready_state.get() == ReadyState::Ended {
            self.ready_state.set(ReadyState::Open);
            self.buffers.borrow().set_ended(false);
            queue_event(self.upcast(), "sourceopen");
        }
    }

    fn check_open(&self) -> ErrorResult {
        if self.is_open() {
            return Ok(());
        }
        Err(Error::InvalidState(Some("The media source isn't open".into())))
    }

    /// Fails if the readyState attribute isn't "open", or if a SourceBuffer is updating.
    fn check_open_and_idle(&self) -> ErrorResult {
        self.check_open()?;
        if self.source_buffers.items().iter().any(|buffer| buffer.Updating()) {
            return Err(Error::InvalidState(Some("A source buffer is updating".into())));
        }
        Ok(())
    }

    /// Passes on what changed in the source buffers.
    pub(crate) fn update_element(&self, cx: &mut JSContext) {
        let Some(element) = self.media_element.get() else {
            return;
        };
        let buffers = self.buffers();

        // <https://www.w3.org/TR/media-source-2/#sourcebuffer-init-segment-received>
        // Step 5.5. If active track flag equals true, then add this SourceBuffer to
        // activeSourceBuffers, in the order of sourceBuffers.
        let mut active = 0;
        for buffer in self.source_buffers.items() {
            if self.active_source_buffers.contains(&buffer) {
                active += 1;
            } else if buffers.is_active(buffer.id()) {
                self.active_source_buffers.insert(active, &buffer);
                active += 1;
            }
        }

        // Step 6. If the HTMLMediaElement's readyState attribute is HAVE_NOTHING, and every
        // SourceBuffer got its first initialization segment, set it to HAVE_METADATA.
        if let Some(header) = buffers.take_header() {
            let video = header.tracks.iter().find(|track| track.codec.is_video());
            let tracks = |is_video: bool, name: &str| {
                let is_there = header.tracks.iter().any(|track| track.codec.is_video() == is_video);
                is_there.then(|| name.to_owned()).into_iter().collect()
            };
            element.playback_metadata_updated(
                cx,
                &Metadata {
                    duration: None,
                    width: video.map_or(0, |track| track.width),
                    height: video.map_or(0, |track| track.height),
                    format: String::new(),
                    is_seekable: true,
                    video_tracks: tracks(true, "video"),
                    audio_tracks: tracks(false, "sound"),
                    is_live: false,
                    title: None,
                },
            );
        }

        element.follow_media_source(cx);
    }

    /// <https://www.w3.org/TR/media-source-2/#end-of-stream-algorithm>
    pub(crate) fn end(&self, cx: &mut JSContext, error: Option<EndOfStreamError>) {
        // Step 1. Change the readyState attribute value to "ended".
        self.ready_state.set(ReadyState::Ended);

        // Step 2. Queue a task to fire an event named sourceended at the MediaSource.
        queue_event(self.upcast(), "sourceended");

        // Step 3.
        match error {
            None => {
                // Run the duration change algorithm with new duration set to the largest track
                // buffer ranges end time across all the track buffers.
                // Notify the media element that it now has all of the media data.
                let buffers = self.buffers();
                buffers.set_duration(buffers.last_times().1);
                buffers.set_ended(true);
                self.update_element(cx);
            },
            Some(error) => {
                if let Some(element) = self.media_element.get() {
                    element.media_source_failed(cx, error);
                }
            },
        }
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaSource> {
        let source_buffers = SourceBufferList::new(cx, window);
        let active_source_buffers = SourceBufferList::new(cx, window);
        let source = MediaSource {
            eventtarget: EventTarget::new_inherited(),
            ready_state: Cell::new(ReadyState::Closed),
            source_buffers: Dom::from_ref(&*source_buffers),
            active_source_buffers: Dom::from_ref(&*active_source_buffers),
            buffers: Default::default(),
            media_element: Default::default(),
        };
        reflect_dom_object_with_proto(cx, Box::new(source), window, proto)
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-sourcebuffers>
    fn SourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.source_buffers)
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-activesourcebuffers>
    fn ActiveSourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.active_source_buffers)
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-readystate>
    fn ReadyState(&self) -> ReadyState {
        self.ready_state.get()
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-duration>
    fn Duration(&self) -> f64 {
        self.buffers.borrow().duration()
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-duration>
    fn SetDuration(&self, cx: &mut JSContext, duration: f64) -> ErrorResult {
        // Step 1. If the value being set is negative or NaN then throw a TypeError.
        if duration.is_nan() || duration < 0. {
            return Err(Error::Type(c"The duration has to be zero or more".to_owned()));
        }

        // Step 2. If the readyState attribute is not "open" then throw an InvalidStateError.
        // Step 3. If the updating attribute equals true on any SourceBuffer in sourceBuffers, then
        // throw an InvalidStateError.
        self.check_open_and_idle()?;

        // Step 4. Run the duration change algorithm with new duration set to the value being
        // assigned to this attribute.
        // <https://www.w3.org/TR/media-source-2/#duration-change-algorithm>
        let buffers = self.buffers();
        // Step 4.1. If the current value of duration is equal to new duration, then return.
        if buffers.duration() == duration {
            return Ok(());
        }
        // Step 4.2. If new duration is less than the highest presentation timestamp of any
        // buffered coded frames, then throw an InvalidStateError.
        let (last, end) = buffers.last_times();
        if duration < last {
            return Err(Error::InvalidState(Some("The end has to be removed first".into())));
        }
        // Step 4.3. Let highest end time be the largest track buffer ranges end time across all the
        // track buffers.
        // Step 4.4. If new duration is less than highest end time, then update new duration to
        // equal highest end time.
        // Step 4.5. Update duration to new duration.
        buffers.set_duration(duration.max(end));
        // Step 4.6. Update the media duration and run the HTMLMediaElement duration change
        // algorithm.
        self.update_element(cx);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-addsourcebuffer>
    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        type_: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        // Step 1. If type is an empty string then throw a TypeError.
        // Step 2. If type contains a MIME type that is not supported, then throw a
        // NotSupportedError.
        check_type(&type_)?;

        // Step 4. If the readyState attribute is not in the "open" state then throw an
        // InvalidStateError.
        self.check_open()?;

        // Step 3. If the user agent can't handle any more SourceBuffer objects, then throw a
        // QuotaExceededError.
        // The player starts once all of them have their first data, and can't get more after that.
        let id = self.buffers.borrow().add_source(&type_.str());
        let id = id.ok_or(Error::QuotaExceeded {
            quota: None,
            requested: None,
        })?;

        // Step 5. Let buffer be a new instance of a ManagedSourceBuffer if this is a
        // ManagedMediaSource, or a SourceBuffer otherwise, with their respective associated
        // resources.
        let buffer = SourceBuffer::new(cx, self, id);

        // Step 7. Append buffer to this's sourceBuffers.
        // Step 8. Queue a task to fire an event named addsourcebuffer at this's sourceBuffers.
        self.source_buffers.insert(self.source_buffers.items().len(), &buffer);

        // Step 9. Return buffer.
        Ok(buffer)
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-removesourcebuffer>
    fn RemoveSourceBuffer(&self, cx: &mut JSContext, buffer: &SourceBuffer) -> ErrorResult {
        // Step 1. If sourceBuffer specifies an object that is not in sourceBuffers then throw a
        // NotFoundError.
        if !self.source_buffers.contains(buffer) {
            return Err(Error::NotFound(Some("The source buffer isn't part of this".into())));
        }

        // Step 2. If the sourceBuffer.updating attribute equals true, then abort it.
        buffer.detach();

        // Step 8. If sourceBuffer is in activeSourceBuffers, then remove it from there.
        self.active_source_buffers.remove(buffer);

        // Step 9. Remove sourceBuffer from sourceBuffers.
        self.source_buffers.remove(buffer);

        // Step 10. Destroy all resources for sourceBuffer.
        self.buffers.borrow().remove_source(buffer.id());
        self.update_element(cx);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-endofstream>
    fn EndOfStream(&self, cx: &mut JSContext, error: Option<EndOfStreamError>) -> ErrorResult {
        // Step 1. If the readyState attribute is not in the "open" state then throw an
        // InvalidStateError.
        // Step 2. If the updating attribute equals true on any SourceBuffer in sourceBuffers, then
        // throw an InvalidStateError.
        self.check_open_and_idle()?;

        // Step 3. Run the end of stream algorithm with the error parameter set to error.
        self.end(cx, error);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-setliveseekablerange>
    fn SetLiveSeekableRange(&self, start: Finite<f64>, end: Finite<f64>) -> ErrorResult {
        // Step 1. If the readyState attribute is not "open" then throw an InvalidStateError.
        self.check_open()?;

        // Step 2. If start is negative or greater than end, then throw a TypeError.
        if *start < 0. || *start > *end {
            return Err(Error::Type(c"The range isn't valid".to_owned()));
        }

        // Step 3. Set live seekable range to be a new normalized TimeRanges object containing a
        // single range.
        self.buffers.borrow().set_live(Some(*start..*end));
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-clearliveseekablerange>
    fn ClearLiveSeekableRange(&self) -> ErrorResult {
        // Step 1. If the readyState attribute is not "open" then throw an InvalidStateError.
        self.check_open()?;

        // Step 2. If live seekable range contains a range, then set it to be a new empty
        // TimeRanges object.
        self.buffers.borrow().set_live(None);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-mediasource-istypesupported>
    fn IsTypeSupported(_: &Window, type_: DOMString) -> bool {
        // Like in other browsers, this wants to know the codecs, but `addSourceBuffer` doesn't.
        buffers::support(&type_.str()) == SupportsMediaType::Probably
    }

    // https://www.w3.org/TR/media-source-2/#dom-mediasource-onsourceopen
    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);

    // https://www.w3.org/TR/media-source-2/#dom-mediasource-onsourceended
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);

    // https://www.w3.org/TR/media-source-2/#dom-mediasource-onsourceclose
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);
}

/// Fails if this isn't the type of something that a page can add.
pub(crate) fn check_type(type_: &DOMString) -> ErrorResult {
    if type_.is_empty() {
        return Err(Error::Type(c"The type is empty".to_owned()));
    }
    if buffers::support(&type_.str()) == SupportsMediaType::No {
        return Err(Error::NotSupported(Some("The type isn't supported".into())));
    }
    Ok(())
}
