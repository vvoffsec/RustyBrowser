/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use rustybrowser_media::buffers::Buffers;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::HTMLMediaElementBinding::HTMLMediaElementMethods;
use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods,
};
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::mediasource::{MediaSource, check_type};
use crate::dom::sourcebufferlist::queue_event;
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};

/// <https://www.w3.org/TR/media-source-2/#sourcebuffer>
#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    /// Not set any more once this was removed from there.
    media_source: MutNullableDom<MediaSource>,
    /// What this is called in the `Buffers` of the media source.
    id: u32,
    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-updating>
    updating: Cell<bool>,
    /// Counts the updates, so that the task of an aborted one does nothing.
    update_id: Cell<u32>,
    /// Whether the range removal algorithm is running.
    is_removing: Cell<bool>,
    /// The page gets the same object as long as nothing changes.
    buffered: MutNullableDom<TimeRanges>,
}

impl SourceBuffer {
    pub(crate) fn new(cx: &mut JSContext, source: &MediaSource, id: u32) -> DomRoot<SourceBuffer> {
        let buffer = SourceBuffer {
            eventtarget: EventTarget::new_inherited(),
            media_source: MutNullableDom::new(Some(source)),
            id,
            updating: Default::default(),
            update_id: Default::default(),
            is_removing: Default::default(),
            buffered: Default::default(),
        };
        reflect_dom_object(cx, Box::new(buffer), source.global().as_window())
    }

    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    /// The media source doesn't have this any more.
    pub(crate) fn detach(&self) {
        self.abort_update();
        self.media_source.set(None);
    }

    /// Fails if this object has been removed from the sourceBuffers attribute of the parent media
    /// source.
    fn source(&self) -> Fallible<DomRoot<MediaSource>> {
        self.media_source
            .get()
            .ok_or(Error::InvalidState(Some("The source buffer was removed".into())))
    }

    /// Fails like `source`, and also if the updating attribute equals true.
    fn idle_source(&self) -> Fallible<DomRoot<MediaSource>> {
        let source = self.source()?;
        if self.updating.get() {
            return Err(Error::InvalidState(Some("The source buffer is updating".into())));
        }
        Ok(source)
    }

    /// Fails like `idle_source`, and also in the middle of a media segment. If the readyState
    /// attribute of the parent media source is in the "ended" state, it's "open" after this.
    fn source_between_segments(&self) -> Fallible<DomRoot<MediaSource>> {
        let source = self.idle_source()?;
        source.reopen();
        if source.buffers().is_in_segment(self.id) {
            return Err(Error::InvalidState(Some("A media segment isn't complete yet".into())));
        }
        Ok(source)
    }

    fn abort_update(&self) {
        if self.updating.replace(false) {
            self.update_id.set(self.update_id.get().wrapping_add(1));
            queue_event(self.upcast(), "abort");
            queue_event(self.upcast(), "updateend");
        }
    }

    /// Runs the action in a task of its own, with the events around it. It's a task of this thread,
    /// because it's short: packets are only taken apart and copied here.
    fn update(
        &self,
        action: impl FnOnce(&Buffers, u32) -> Result<(), &'static str> + Send + 'static,
    ) {
        let update_id = self.update_id.get().wrapping_add(1);
        self.update_id.set(update_id);
        self.updating.set(true);
        queue_event(self.upcast(), "updatestart");

        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(update_source_buffer: move |cx| {
                let this = this.root();
                if this.update_id.get() != update_id {
                    return;
                }
                let Some(source) = this.media_source.get() else {
                    return;
                };
                let buffers = source.buffers();
                let result = action(&buffers, this.id);
                source.update_element(cx);
                // The page can hear about new tracks before this returns.
                if this.update_id.get() != update_id {
                    return;
                }
                this.updating.set(false);
                this.is_removing.set(false);
                if let Err(error) = result {
                    // <https://www.w3.org/TR/media-source-2/#sourcebuffer-append-error>
                    warn!("Could not append: {error}");
                    buffers.restart(this.id);
                    queue_event(this.upcast(), "error");
                    queue_event(this.upcast(), "updateend");
                    source.end(cx, Some(EndOfStreamError::Decode));
                } else {
                    queue_event(this.upcast(), "update");
                    queue_event(this.upcast(), "updateend");
                }
            }));
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        let source = self.media_source.get();
        if source.is_some_and(|source| source.buffers().settings(self.id).is_sequence) {
            AppendMode::Sequence
        } else {
            AppendMode::Segments
        }
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-mode>
    fn SetMode(&self, mode: AppendMode) -> ErrorResult {
        // Step 4. If generate timestamps flag equals true and new mode equals "segments", then throw
        // a TypeError.
        // Steps 1-3 and 5-6.
        let has_no_times = self.idle_source()?.buffers().has_no_times(self.id);
        if has_no_times && mode == AppendMode::Segments {
            return Err(Error::Type(c"This type has no timestamps".to_owned()));
        }
        let source = self.source_between_segments()?;

        // Step 7. If the new mode equals "sequence", then set the group start timestamp to the group
        // end timestamp.
        // Step 8. Update the attribute to new mode.
        source.buffers().set_sequence(self.id, mode == AppendMode::Sequence);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.updating.get()
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-buffered>
    fn GetBuffered(&self, cx: &mut JSContext) -> Fallible<DomRoot<TimeRanges>> {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the parent
        // media source then throw an InvalidStateError.
        let source = self.source()?;

        // Steps 2-4.
        let mut ranges = TimeRangesContainer::default();
        for range in source.buffers().source_buffered(self.id) {
            let _ = ranges.add(range.start, range.end);
        }

        // Step 5. If intersection ranges does not contain the exact same range information as the
        // current value of this attribute, then update the current value of this attribute to
        // intersection ranges.
        if let Some(buffered) = self.buffered.get()
            && *buffered.ranges() == ranges
        {
            return Ok(buffered);
        }
        let buffered = TimeRanges::new(cx, self.global().as_window(), ranges);
        self.buffered.set(Some(&buffered));

        // Step 6. Return the current value of this attribute.
        Ok(buffered)
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        let source = self.media_source.get();
        Finite::wrap(source.map_or(0., |source| source.buffers().settings(self.id).offset))
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-timestampoffset>
    fn SetTimestampOffset(&self, offset: Finite<f64>) -> ErrorResult {
        // Steps 1-5.
        let source = self.source_between_segments()?;

        // Step 6. If the mode attribute equals "sequence", then set the group start timestamp to new
        // timestamp offset.
        // Step 7. Update the attribute to new timestamp offset.
        source.buffers().set_offset(self.id, *offset);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        let source = self.media_source.get();
        Finite::wrap(source.map_or(0., |source| source.buffers().settings(self.id).window.start))
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-appendwindowstart>
    fn SetAppendWindowStart(&self, start: Finite<f64>) -> ErrorResult {
        // Steps 1-2.
        let buffers = self.idle_source()?.buffers();

        // Step 3. If the new value is less than 0 or greater than or equal to appendWindowEnd then
        // throw a TypeError.
        let end = buffers.settings(self.id).window.end;
        if *start < 0. || *start >= end {
            return Err(Error::Type(c"The start isn't before the end".to_owned()));
        }

        // Step 4. Update the attribute to the new value.
        buffers.set_window(self.id, *start..end);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> f64 {
        let source = self.media_source.get();
        source.map_or(f64::INFINITY, |source| source.buffers().settings(self.id).window.end)
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-appendwindowend>
    fn SetAppendWindowEnd(&self, end: f64) -> ErrorResult {
        // Steps 1-2.
        let buffers = self.idle_source()?.buffers();

        // Step 3. If the new value equals NaN, then throw a TypeError.
        // Step 4. If the new value is less than or equal to appendWindowStart then throw a
        // TypeError.
        let start = buffers.settings(self.id).window.start;
        if end.is_nan() || end <= start {
            return Err(Error::Type(c"The end isn't after the start".to_owned()));
        }

        // Step 5. Update the attribute to the new value.
        buffers.set_window(self.id, start..end);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(&self, no_gc: &NoGC, data: ArrayBufferViewOrArrayBuffer) -> ErrorResult {
        // Step 1. Run the prepare append algorithm.
        // <https://www.w3.org/TR/media-source-2/#sourcebuffer-prepare-append>
        // Step 1.1. If the SourceBuffer has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError.
        // Step 1.2. If the updating attribute equals true, then throw an InvalidStateError.
        let source = self.idle_source()?;

        // Step 1.4. If the HTMLMediaElement's error attribute is not null, then throw an
        // InvalidStateError.
        let element = source.media_element();
        if element.as_ref().is_some_and(|element| element.GetError().is_some()) {
            return Err(Error::InvalidState(Some("The media element has an error".into())));
        }

        // Step 1.5. If the readyState attribute of the parent media source is in the "ended" state
        // then set it to "open".
        source.reopen();

        // Step 1.6. Run the coded frame eviction algorithm.
        // Step 1.7. If the buffer full flag equals true, then throw a QuotaExceededError.
        let data = get_buffer_source_slice(&data, no_gc);
        let position = element.map_or(0., |element| *element.CurrentTime());
        if !source.buffers().make_room(self.id, position, data.len()) {
            return Err(Error::QuotaExceeded {
                quota: None,
                requested: None,
            });
        }

        // Step 2. Add data to the end of the input buffer.
        // Steps 3-5.
        let data = data.to_vec();
        self.update(move |buffers, id| buffers.append(id, &data));
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-abort>
    fn Abort(&self) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the parent
        // media source then throw an InvalidStateError.
        let source = self.source()?;

        // Step 2. If the readyState attribute of the parent media source is not in the "open" state
        // then throw an InvalidStateError.
        if !source.is_open() {
            return Err(Error::InvalidState(Some("The media source isn't open".into())));
        }

        // Step 3. If the range removal algorithm is running, then throw an InvalidStateError.
        if self.is_removing.get() {
            return Err(Error::InvalidState(Some("Data is being removed".into())));
        }

        // Step 4. If the updating attribute equals true, then abort the buffer append algorithm.
        self.abort_update();

        // Step 5. Run the reset parser state algorithm.
        let buffers = source.buffers();
        buffers.restart(self.id);

        // Step 6. Set appendWindowStart to the presentation start time.
        // Step 7. Set appendWindowEnd to positive Infinity.
        buffers.set_window(self.id, 0. ..f64::INFINITY);
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-changetype>
    fn ChangeType(&self, type_: DOMString) -> ErrorResult {
        // Step 1. If type is an empty string then throw a TypeError.
        // Step 4. If type contains a MIME type that is not supported, then throw a
        // NotSupportedError.
        let result = check_type(&type_);
        if matches!(result, Err(Error::Type(_))) {
            return result;
        }

        // Step 2. If this object has been removed from the sourceBuffers attribute of the parent
        // media source, then throw an InvalidStateError.
        // Step 3. If the updating attribute equals true, then throw an InvalidStateError.
        let source = self.idle_source()?;
        result?;

        // Step 5. If the readyState attribute of the parent media source is in the "ended" state
        // then set it to "open".
        source.reopen();

        // Step 6. Run the reset parser state algorithm.
        // Step 9. Set the pending initialization segment for changeType flag to true.
        source.buffers().change_kind(self.id, &type_.str());
        Ok(())
    }

    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-remove>
    fn Remove(&self, start: Finite<f64>, end: f64) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the parent
        // media source then throw an InvalidStateError.
        // Step 2. If the updating attribute equals true, then throw an InvalidStateError.
        let source = self.idle_source()?;

        // Step 3. If duration equals NaN, then throw a TypeError.
        // Step 4. If start is negative or greater than duration, then throw a TypeError.
        // Step 5. If end is less than or equal to start or end equals NaN, then throw a TypeError.
        let duration = source.Duration();
        if duration.is_nan() || *start < 0. || *start > duration || end.is_nan() || end <= *start {
            return Err(Error::Type(c"The range isn't valid".to_owned()));
        }

        // Step 6. If the readyState attribute of the parent media source is in the "ended" state
        // then set it to "open".
        source.reopen();

        // Step 7. Run the range removal algorithm with start and end as the start and end of the
        // removal range.
        self.is_removing.set(true);
        self.update(move |buffers, id| {
            buffers.remove(id, *start..end);
            Ok(())
        });
        Ok(())
    }

    // https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-onupdatestart
    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);

    // https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-onupdate
    event_handler!(update, GetOnupdate, SetOnupdate);

    // https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-onupdateend
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);

    // https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-onerror
    event_handler!(error, GetOnerror, SetOnerror);

    // https://www.w3.org/TR/media-source-2/#dom-sourcebuffer-onabort
    event_handler!(abort, GetOnabort, SetOnabort);
}
