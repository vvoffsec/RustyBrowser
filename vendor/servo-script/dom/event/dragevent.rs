/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use euclid::Point2D;
use js::context::JSContext;
use js::rust::HandleObject;
use keyboard_types::Modifiers;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_traits::MouseButtons;
use style::Atom;
use style_traits::CSSPixel;

use crate::dom::bindings::codegen::Bindings::DragEventBinding::{DragEventInit, DragEventMethods};
use crate::dom::bindings::codegen::Bindings::MouseEventBinding::MouseEventMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::datatransfer::DataTransfer;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::mouseevent::MouseEvent;
use crate::dom::window::Window;

/// <https://html.spec.whatwg.org/multipage/#the-dragevent-interface>
#[dom_struct]
pub(crate) struct DragEvent {
    mouseevent: MouseEvent,
    data_transfer: MutNullableDom<DataTransfer>,
}

impl DragEvent {
    pub(crate) fn new_uninitialized(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        data_transfer: Option<&DataTransfer>,
    ) -> DomRoot<DragEvent> {
        let event = DragEvent {
            mouseevent: MouseEvent::new_inherited(),
            data_transfer: MutNullableDom::new(data_transfer),
        };
        reflect_dom_object_with_proto(cx, Box::new(event), window, proto)
    }

    /// An event of the browser itself, at this point of the viewport.
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        event_type: Atom,
        cancelable: EventCancelable,
        point: Point2D<f32, CSSPixel>,
        data_transfer: &DataTransfer,
    ) -> DomRoot<DragEvent> {
        let page_point = point + window.scroll_offset(cx).cast_unit();
        let event = Self::new_uninitialized(cx, window, None, Some(data_transfer));
        event.mouseevent.initialize_mouse_event(
            event_type,
            EventBubbles::Bubbles,
            cancelable,
            Some(window),
            0,
            point.to_i32(),
            point.to_i32(),
            page_point.to_i32(),
            Modifiers::empty(),
            0i16.into(),
            MouseButtons::empty(),
            None,
            None,
        );
        event.upcast::<Event>().set_trusted(true);
        event.upcast::<Event>().set_composed(true);
        event
    }
}

impl DragEventMethods<crate::DomTypeHolder> for DragEvent {
    /// <https://html.spec.whatwg.org/multipage/#the-dragevent-interface>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        event_type: DOMString,
        init: &DragEventInit,
    ) -> DomRoot<DragEvent> {
        let mouse = &init.parent;
        let ui = &mouse.parent.parent;
        let client_point = Point2D::<i32, CSSPixel>::new(mouse.clientX, mouse.clientY);
        let page_point = client_point + window.scroll_offset(cx).cast_unit().to_i32();
        let event = Self::new_uninitialized(cx, window, proto, init.dataTransfer.as_deref());
        event.mouseevent.initialize_mouse_event(
            event_type.into(),
            EventBubbles::from(ui.parent.bubbles),
            EventCancelable::from(ui.parent.cancelable),
            ui.view.as_deref(),
            ui.detail,
            Point2D::new(mouse.screenX, mouse.screenY),
            client_point,
            page_point,
            mouse.parent.modifiers(),
            mouse.button.into(),
            MouseButtons::from_bits_retain(mouse.buttons),
            mouse.relatedTarget.as_deref(),
            None,
        );
        event.upcast::<Event>().set_composed(ui.parent.composed);
        event
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dragevent-datatransfer>
    fn GetDataTransfer(&self) -> Option<DomRoot<DataTransfer>> {
        self.data_transfer.get()
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.mouseevent.IsTrusted()
    }
}
