/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::SourceBufferListBinding::SourceBufferListMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::eventtarget::EventTarget;
use crate::dom::sourcebuffer::SourceBuffer;
use crate::dom::window::Window;

/// <https://www.w3.org/TR/media-source-2/#sourcebufferlist>
#[dom_struct]
pub(crate) struct SourceBufferList {
    eventtarget: EventTarget,
    buffers: DomRefCell<Vec<Dom<SourceBuffer>>>,
}

impl SourceBufferList {
    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<SourceBufferList> {
        let list = SourceBufferList {
            eventtarget: EventTarget::new_inherited(),
            buffers: Default::default(),
        };
        reflect_dom_object(cx, Box::new(list), window)
    }

    /// A copy, because events for the page can change the list.
    pub(crate) fn items(&self) -> Vec<DomRoot<SourceBuffer>> {
        self.buffers.borrow().iter().map(|buffer| DomRoot::from_ref(&**buffer)).collect()
    }

    pub(crate) fn contains(&self, buffer: &SourceBuffer) -> bool {
        self.buffers.borrow().iter().any(|other| **other == *buffer)
    }

    pub(crate) fn insert(&self, index: usize, buffer: &SourceBuffer) {
        self.buffers.borrow_mut().insert(index, Dom::from_ref(buffer));
        queue_event(self.upcast(), "addsourcebuffer");
    }

    pub(crate) fn remove(&self, buffer: &SourceBuffer) {
        if self.contains(buffer) {
            self.buffers.borrow_mut().retain(|other| **other != *buffer);
            queue_event(self.upcast(), "removesourcebuffer");
        }
    }

    pub(crate) fn clear(&self) {
        if !self.buffers.take().is_empty() {
            queue_event(self.upcast(), "removesourcebuffer");
        }
    }
}

/// Queues a task to fire an event, in order with those of the media element.
pub(crate) fn queue_event(target: &EventTarget, name: &'static str) {
    let this = Trusted::new(target);
    target
        .global()
        .task_manager()
        .media_element_task_source()
        .queue(task!(fire_media_source_event: move |cx| {
            this.root().fire_event(cx, Atom::from(name));
        }));
}

impl SourceBufferListMethods<crate::DomTypeHolder> for SourceBufferList {
    /// <https://www.w3.org/TR/media-source-2/#dom-sourcebufferlist-length>
    fn Length(&self) -> u32 {
        self.buffers.borrow().len() as u32
    }

    /// <https://www.w3.org/TR/media-source-2/#dfn-sourcebufferlist-getter>
    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<SourceBuffer>> {
        let buffers = self.buffers.borrow();
        buffers.get(index as usize).map(|buffer| DomRoot::from_ref(&**buffer))
    }

    // https://www.w3.org/TR/media-source-2/#dom-sourcebufferlist-onaddsourcebuffer
    event_handler!(addsourcebuffer, GetOnaddsourcebuffer, SetOnaddsourcebuffer);

    // https://www.w3.org/TR/media-source-2/#dom-sourcebufferlist-onremovesourcebuffer
    event_handler!(removesourcebuffer, GetOnremovesourcebuffer, SetOnremovesourcebuffer);
}
