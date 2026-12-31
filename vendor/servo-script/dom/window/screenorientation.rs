/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::bindings::codegen::Bindings::ScreenOrientationBinding::{
    OrientationLockType, OrientationType, ScreenOrientationMethods,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::eventtarget::EventTarget;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::window::Window;

/// How the screen is turned. For a page, its own area is the screen, see [`Window::client_window`],
/// so this tells nothing that `innerWidth` and `innerHeight` don't.
/// shortcut: there is no `change` event, for when the browser runs on screens that turn.
/// <https://w3c.github.io/screen-orientation/#screenorientation-interface>
#[dom_struct]
pub(crate) struct ScreenOrientation {
    eventtarget: EventTarget,
    window: Dom<Window>,
}

impl ScreenOrientation {
    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        let orientation = Self {
            eventtarget: EventTarget::new_inherited(),
            window: Dom::from_ref(window),
        };
        reflect_dom_object(cx, Box::new(orientation), window)
    }
}

impl ScreenOrientationMethods<crate::DomTypeHolder> for ScreenOrientation {
    /// <https://w3c.github.io/screen-orientation/#lock-method>
    fn Lock(&self, cx: &mut CurrentRealm, _: OrientationLockType) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        promise.reject_error(cx, Error::NotSupported(None));
        promise
    }

    /// <https://w3c.github.io/screen-orientation/#unlock-method>
    fn Unlock(&self) {}

    /// <https://w3c.github.io/screen-orientation/#type-attribute>
    fn Type(&self) -> OrientationType {
        let size = self.window.client_window().size();
        if size.height > size.width {
            OrientationType::Portrait_primary
        } else {
            OrientationType::Landscape_primary
        }
    }

    /// <https://w3c.github.io/screen-orientation/#angle-attribute>
    fn Angle(&self) -> u16 {
        0
    }

    // <https://w3c.github.io/screen-orientation/#onchange-event-handler-attribute>
    event_handler!(change, GetOnchange, SetOnchange);
}
