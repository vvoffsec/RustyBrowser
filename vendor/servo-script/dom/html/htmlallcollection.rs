/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::HTMLAllCollectionBinding::HTMLAllCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::HTMLCollection;
use crate::dom::node::Node;
use crate::dom::window::Window;

/// Scripts take this object for `undefined`, because `document.all` is how old pages find out that
/// they run in Internet Explorer. The flag for that is in the generated code.
/// <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface>
#[dom_struct]
pub(crate) struct HTMLAllCollection {
    reflector_: Reflector,
    elements: Dom<HTMLCollection>,
}

impl HTMLAllCollection {
    pub(crate) fn new(cx: &mut JSContext, window: &Window, root: &Node) -> DomRoot<Self> {
        let elements = HTMLCollection::new_with_filter_fn(cx, window, root, |_, _| true);
        let all = Self {
            reflector_: Reflector::new(),
            elements: Dom::from_ref(&*elements),
        };
        reflect_dom_object(cx, Box::new(all), window)
    }
}

impl HTMLAllCollectionMethods<crate::DomTypeHolder> for HTMLAllCollection {
    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.elements.Length(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-item>
    fn Item(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.elements.Item(cx, index)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-nameditem>
    fn NamedItem(&self, cx: &JSContext, name: DOMString) -> Option<DomRoot<Element>> {
        self.elements.NamedItem(cx, name)
    }
}
