/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Files that the person drags from another program into the page.

use std::cell::RefCell;
use std::rc::Rc;

use embedder_traits::{EmbedderControlRequest, FilePickerRequest, SelectedFile};
use euclid::Point2D;
use js::context::JSContext;
use layout_api::HitTestFlags;
use script_bindings::codegen::GenericBindings::DataTransferBinding::DataTransferMethods;
use script_bindings::codegen::GenericBindings::HTMLInputElementBinding::HTMLInputElementMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::{Dom, DomRoot};
use style::Atom;
use style_traits::CSSPixel;

use crate::dom::bindings::refcounted::Trusted;
use crate::dom::datatransfer::DataTransfer;
use crate::dom::document::Document;
use crate::dom::document_embedder_controls::ControlElement;
use crate::dom::dragevent::DragEvent;
use crate::dom::element::Element;
use crate::dom::event::{Event, EventCancelable};
use crate::dom::file::File;
use crate::dom::html::htmliframeelement::HTMLIFrameElement;
use crate::dom::html::form_controls::htmlinputelement::HTMLInputElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::drag::drag_data_store::{DragDataStore, Kind, Mode};

type Point = Point2D<f32, CSSPixel>;

impl Document {
    /// The person holds files over this point of the viewport, or lets go of them there. Outside of
    /// it, they have left the page. Returns whether something here takes the files.
    /// <https://html.spec.whatwg.org/multipage/#drag-and-drop-processing-model>
    pub(crate) fn drag_files(&self, cx: &mut JSContext, point: Point, is_dropped: bool) -> bool {
        let target = self
            .window()
            .hit_test_from_point_in_viewport(cx, HitTestFlags::empty(), point)
            .and_then(|hit| {
                hit.node
                    .inclusive_ancestors(ShadowIncluding::Yes)
                    .find_map(DomRoot::downcast::<Element>)
            })
            // A frame can be from another site, and would have to get them itself.
            .filter(|target| !target.is::<HTMLIFrameElement>());
        let last = self.drag_target().get();
        self.drag_target().set(target.as_deref());
        if target != last {
            // The page only hears that there are files.
            if let Some(target) = &target {
                self.fire_drag_event(cx, target, "dragenter", point, Vec::new());
            }
            if let Some(last) = last {
                self.fire_drag_event(cx, &last, "dragleave", point, Vec::new());
            }
        }
        let Some(target) = target else { return false };
        let is_wanted = self.fire_drag_event(cx, &target, "dragover", point, Vec::new());
        let input = target
            .upcast::<Node>()
            .inclusive_ancestors(ShadowIncluding::Yes)
            .find_map(DomRoot::downcast::<HTMLInputElement>)
            .filter(|input| input.takes_files());
        if !is_dropped {
            return is_wanted || input.is_some();
        }

        self.drag_target().set(None);
        if is_wanted {
            // The window gives the files that were dropped, without asking the person.
            let request = FilePickerRequest {
                origin: self.window().origin().immutable().clone(),
                current_paths: Vec::new(),
                filter_patterns: Vec::new(),
                allow_select_multiple: true,
                accept_current_paths_for_testing: false,
                select_directory: false,
            };
            self.embedder_controls().show_embedder_control(
                cx,
                ControlElement::Drop(Dom::from_ref(&*target), point),
                EmbedderControlRequest::FilePicker(request),
                None,
            );
            return true;
        }
        self.fire_drag_event(cx, &target, "dragleave", point, Vec::new());
        if let Some(input) = &input {
            input.take_dropped_files(cx);
        }
        input.is_some()
    }

    /// Gives the page the files that were dropped on `target`.
    pub(crate) fn drop_files(
        &self,
        cx: &mut JSContext,
        target: &Element,
        point: Point,
        files: Vec<SelectedFile>,
    ) {
        let name = if files.is_empty() {
            "dragleave"
        } else {
            "drop"
        };
        self.fire_drag_event(cx, target, name, point, files);
    }

    /// Returns whether the page wants the files.
    fn fire_drag_event(
        &self,
        cx: &mut JSContext,
        target: &Element,
        name: &'static str,
        point: Point,
        files: Vec<SelectedFile>,
    ) -> bool {
        let window = self.window();
        let mut store = DragDataStore::new();
        if files.is_empty() {
            let _ = store.add(Kind::File {
                bytes: Vec::new(),
                name: Default::default(),
                type_: String::new(),
            });
        } else {
            store.set_mode(Mode::ReadOnly);
        }
        for file in files {
            let file = File::new_from_selected(cx, window, file);
            let _ = store.add(Kind::Selected(Trusted::new(&*file)));
        }
        let store = Rc::new(RefCell::new(Some(store)));
        let data = DataTransfer::new(cx, window, store.clone());
        data.SetDropEffect("copy".into());
        let cancelable = if name == "dragleave" {
            EventCancelable::NotCancelable
        } else {
            EventCancelable::Cancelable
        };
        let event = DragEvent::new(cx, window, Atom::from(name), cancelable, point, &data);
        let event = event.upcast::<Event>();
        let is_prevented = !event.dispatch(cx, target.upcast(), false);
        // It's only for as long as the page hears of it.
        store.take();
        is_prevented && data.DropEffect() != "none"
    }
}
