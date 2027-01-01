/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;

use app_units::Au;
use atomic_refcell::AtomicRefCell;
use base64::Engine as _;
use cssparser::Parser;
use dom_struct::dom_struct;
use euclid::Size2D;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use layout_api::{BoxAreaType, SVGElementData};
use percent_encoding::percent_decode_str;
use servo_arc::Arc as ServoArc;
use servo_url::ServoUrl;
use style::attr::{AttrValue, parse_double};
use style::parser::ParserContext;
use style::properties::{ComputedValues, LonghandId, PropertyDeclarationId};
use style::str::char_is_whitespace;
use style::stylesheets::Origin;
use style::url::ComputedUrl;
use style::values::computed::color::Color;
use style::values::computed::svg::SVGPaint;
use style::values::generics::svg::{SVGPaintFallback, SVGPaintKind};
use style::values::specified::LengthPercentage;
use style_traits::{CSSPixel, ParsingMode, ToCss};
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::console::Console;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    ChildrenMutation, CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext,
};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;
use crate::dom::window::redraw;

/// What the look of a drawing depends on.
struct DrawnWith {
    /// Changes with its markup.
    version: u64,
    /// The styles of its elements, in the order of the tree. Some that are never shown have none.
    styles: Vec<Option<ServoArc<ComputedValues>>>,
    /// The size of its box, if there is no `viewBox` that fits it into any box.
    size: Option<Size2D<Au, CSSPixel>>,
    /// Which web fonts there were for it, if it has text.
    fonts: Option<usize>,
}

impl DrawnWith {
    fn looks_like(&self, other: &Self) -> bool {
        let mut styles = self.styles.iter().zip(&other.styles).enumerate();
        self.version == other.version &&
            self.size == other.size &&
            self.fonts == other.fonts &&
            self.styles.len() == other.styles.len() &&
            styles.all(|(index, styles)| match styles {
                (Some(one), Some(other)) => {
                    ServoArc::ptr_eq(one, other) || Self::draws_like(one, other, index == 0)
                },
                (one, other) => one.is_none() && other.is_none(),
            })
    }

    fn draws_like(one: &ComputedValues, other: &ComputedValues, is_root: bool) -> bool {
        one.get_inherited_text().get_color() == other.get_inherited_text().get_color() &&
            one.get_inherited_svg() == other.get_inherited_svg() &&
            // Layout applies the others to the whole drawing.
            (is_root ||
                (one.get_box().display.is_none() == other.get_box().display.is_none() &&
                    one.get_effects().opacity == other.get_effects().opacity &&
                    one.get_inherited_box().visibility == other.get_inherited_box().visibility))
    }
}

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    viewbox_ratio: Cell<Option<f32>>,
    // The XML source of subtree rooted at this SVG element, serialized into
    // a base64 encoded `data:` url. This is cached to avoid recomputation
    // on each layout and is replaced when the subtree or its styles change.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<ServoUrl, ()>>>,
    /// What the cached source was made with.
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo"]
    drawn_with: RefCell<Option<DrawnWith>>,
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            viewbox_ratio: Default::default(),
            cached_serialized_data_url: Default::default(),
            drawn_with: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_weak_referenceable_node_with_proto(
            cx,
            Rc::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    /// Makes the source of the picture, if there is none yet or if it would look different now.
    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut js::context::JSContext) {
        let window = self.owner_window();
        let node = self.upcast::<Node>();
        let styles = node
            .traverse_preorder_unrooted(cx.no_gc(), ShadowIncluding::No)
            .filter_map(|node| Some(node.downcast::<Element>()?.style_without_reflow()))
            .collect();
        let size = if self.viewbox_ratio.get().is_none() {
            window
                .box_area_query_without_reflow(node, BoxAreaType::Content, true)
                .map(|area| area.size)
        } else {
            None
        };
        let has_text = node
            .traverse_preorder_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|node| {
                node.downcast::<Element>()
                    .is_some_and(|element| *element.local_name() == local_name!("text"))
            });
        let fonts = has_text.then(|| window.font_context().version_for_drawings());
        let now = DrawnWith {
            version: node.inclusive_descendants_version(),
            styles,
            size,
            fonts,
        };

        if self.cached_serialized_data_url.borrow().is_some() {
            let looks_the_same = self
                .drawn_with
                .borrow()
                .as_ref()
                .is_some_and(|before| before.looks_like(&now));
            if looks_the_same {
                *self.drawn_with.borrow_mut() = Some(now);
                return;
            }
            // One picture at a time, so that a color which always changes doesn't fill the memory
            // or keep the drawing from being shown. Its arrival brings us back here.
            if window.is_waiting_for_picture_of(node) {
                return;
            }
        }

        let source = self.serialize_subtree(cx, size, fonts);
        *self.drawn_with.borrow_mut() = Some(now);
        let former = self
            .cached_serialized_data_url
            .borrow_mut()
            .replace(source.clone());
        if former.as_ref() == Some(&source) {
            return;
        }
        if let Some(Ok(former)) = former {
            self.evict_source(&former);
        }
        redraw(cx.no_gc(), node);
    }

    pub(crate) fn is_drawn(&self) -> bool {
        self.cached_serialized_data_url.borrow().is_some()
    }

    pub(crate) fn has_source(&self, url: &ServoUrl) -> bool {
        matches!(&*self.cached_serialized_data_url.borrow(), Some(Ok(own)) if own == url)
    }

    fn serialize_subtree(
        &self,
        cx: &mut JSContext,
        size: Option<Size2D<Au, CSSPixel>>,
        fonts: Option<usize>,
    ) -> Result<ServoUrl, ()> {
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = Node::clone(
            cx,
            self.upcast(),
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            return Err(());
        }

        self.write_styles(cx, &cloned_node);
        if let Some(root) = cloned_node.downcast::<Element>() {
            for (name, length) in [
                (local_name!("width"), size.map(|size| size.width)),
                (local_name!("height"), size.map(|size| size.height)),
            ] {
                if let Some(length) = length {
                    let length = format!("{}px", length.to_f32_px());
                    root.set_attribute(cx, &name, AttrValue::LengthPercentage(length, None));
                } else if self.viewbox_ratio.get().is_some() {
                    // The view box goes into the box from layout, whatever these say.
                    root.remove_attribute(cx, &ns!(), &name);
                }
            }
        }
        self.process_use_elements(cx, &cloned_node);

        let xml_source = cloned_node
            .xml_serialize(TraversalScope::IncludeNode)
            .map_err(|_| ())?;

        let mut xml_source: String = xml_source.into();
        if let Some(fonts) = fonts {
            // Another source, so that it's drawn again with the new fonts.
            xml_source.push_str(&format!("<!--{fonts}-->"));
        }
        let base64_encoded_source = base64::engine::general_purpose::STANDARD.encode(xml_source);
        let data_url = format!("data:image/svg+xml;base64,{base64_encoded_source}");
        ServoUrl::parse(&data_url)
            .map_err(|error| error!("Unable to parse serialized SVG data url: {error}"))
    }

    /// Writes what the style sheets of the page say into a copy of this element, because whoever
    /// draws it only knows the copy. These are the styles of unvisited links, never the others.
    fn write_styles(&self, cx: &mut JSContext, copy: &Node) {
        let document = self.owner_document();
        let lock = document.style_shared_author_lock();
        let initial = self
            .owner_window()
            .layout()
            .device()
            .default_computed_values_arc()
            .clone();
        let elements = |root: &Node| {
            root.traverse_preorder(ShadowIncluding::No)
                .filter_map(DomRoot::downcast::<Element>)
        };
        for (index, (element, copy)) in elements(self.upcast()).zip(elements(copy)).enumerate() {
            if element.namespace() != &ns!(svg) {
                continue;
            }
            let Some(style) = element.style_without_reflow() else {
                continue;
            };
            let is_root = index == 0;
            let parent_style = if is_root {
                None
            } else {
                element
                    .upcast::<Node>()
                    .GetParentElement()
                    .and_then(|parent| parent.style_without_reflow())
            };
            let parent_style = parent_style.as_ref().unwrap_or(&initial);
            let style_attribute = element.style_attribute().borrow().clone();
            let is_in_style_attribute = |property| {
                style_attribute.as_ref().is_some_and(|block| {
                    block
                        .read_with(&lock.read())
                        .contains(PropertyDeclarationId::Longhand(property))
                })
            };
            let mut declarations = String::new();
            // Layout applies it to the whole drawing already.
            if is_root && is_in_style_attribute(LonghandId::Transform) {
                declarations.push_str("transform:none!important;");
            }

            for (name, property) in [
                (local_name!("color"), LonghandId::Color),
                (local_name!("fill"), LonghandId::Fill),
                (local_name!("fill-opacity"), LonghandId::FillOpacity),
                (local_name!("fill-rule"), LonghandId::FillRule),
                (local_name!("stroke"), LonghandId::Stroke),
                (local_name!("stroke-width"), LonghandId::StrokeWidth),
                (local_name!("stroke-linecap"), LonghandId::StrokeLinecap),
                (local_name!("stroke-linejoin"), LonghandId::StrokeLinejoin),
                (
                    local_name!("stroke-miterlimit"),
                    LonghandId::StrokeMiterlimit,
                ),
                (local_name!("stroke-dasharray"), LonghandId::StrokeDasharray),
                (
                    local_name!("stroke-dashoffset"),
                    LonghandId::StrokeDashoffset,
                ),
                (local_name!("stroke-opacity"), LonghandId::StrokeOpacity),
                (local_name!("opacity"), LonghandId::Opacity),
                // Layout applies the last two to the whole drawing.
                (local_name!("visibility"), LonghandId::Visibility),
                (local_name!("display"), LonghandId::Display),
            ]
            .into_iter()
            .take(if is_root { 13 } else { 15 })
            {
                let value = if is_root && property == LonghandId::Opacity {
                    // This too.
                    "1".to_owned()
                } else {
                    self.value_for_drawing(&style, property)
                };
                if is_in_style_attribute(property) {
                    declarations.push_str(&format!("{name}:{value}!important;"));
                    continue;
                }
                let otherwise = if property.inherited() {
                    parent_style
                } else {
                    &initial
                };
                // An attribute leaves the rules in a `<style>` of the drawing in charge, which only
                // the one who draws it knows.
                if copy.has_attribute(&name) || value != self.value_for_drawing(otherwise, property)
                {
                    copy.set_attribute(cx, &name, AttrValue::String(value));
                }
            }

            if let Some(block) = style_attribute &&
                !declarations.is_empty()
            {
                declarations.push_str(&copy.get_string_attribute(&local_name!("style")).str());
                // As text, it would be held against the page's policy for inline styles again.
                let value = AttrValue::Declaration {
                    block,
                    lock: lock.clone(),
                    serialization: OnceLock::from(declarations),
                };
                copy.set_attribute(cx, &local_name!("style"), value);
            }
        }
    }

    /// The value in a form that `usvg` reads. It only knows older colors, and `currentColor` in
    /// this spelling.
    fn value_for_drawing(&self, style: &ComputedValues, property: LonghandId) -> String {
        let color = |color: &Color| match color {
            Color::CurrentColor => "currentColor".to_owned(),
            color => style
                .resolve_color(color)
                .into_srgb_legacy()
                .to_css_string(),
        };
        let paint = |paint: &SVGPaint| {
            let fallback = match &paint.fallback {
                SVGPaintFallback::Color(fallback) => color(fallback),
                _ => "none".to_owned(),
            };
            match &paint.kind {
                SVGPaintKind::Color(paint) => color(paint),
                SVGPaintKind::PaintServer(url) => match self.id_in_this_document(url) {
                    Some(id) => format!("url(#{id}) {fallback}"),
                    None => fallback,
                },
                _ => "none".to_owned(),
            }
        };
        match property {
            LonghandId::Color => color(&Color::Absolute(*style.get_inherited_text().get_color())),
            LonghandId::Fill => paint(style.get_inherited_svg().get_fill()),
            LonghandId::Stroke => paint(style.get_inherited_svg().get_stroke()),
            LonghandId::Display if !style.get_box().display.is_none() => "inline".to_owned(),
            _ => style.computed_value_to_string(PropertyDeclarationId::Longhand(property)),
        }
    }

    /// The part after `#`, so that no address of anything else gets into the drawing.
    fn id_in_this_document<'a>(&self, url: &'a ComputedUrl) -> Option<Cow<'a, str>> {
        let (address, id) = url.url()?.as_str().split_once('#')?;
        let id = percent_decode_str(id).decode_utf8().ok()?;
        let document = self.owner_document();
        let is_here = [document.url(), document.base_url()]
            .iter()
            .any(|own| own.as_str().split('#').next() == Some(address));
        (is_here && !id.contains(['(', ')', '"', '\'', '\\', ';'])).then_some(id)
    }

    fn process_use_elements(&self, cx: &mut JSContext, root_node: &Node) {
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() &&
                element.local_name() == &local_name!("use")
            {
                self.process_single_use_element(cx, element, root_node)
            }
        }
    }

    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        root_node: &Node,
    ) {
        let href = use_element.get_string_attribute(&local_name!("href"));
        let Some(id_string) = href.str().strip_prefix("#").map(DOMString::from) else {
            return;
        };

        let document = self.upcast::<Node>().owner_doc();
        let Some(referenced_element) = document.GetElementById(cx, id_string) else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return;
        };

        let cloned_node = Node::clone(
            cx,
            referenced_node,
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        let _ = root_node.AppendChild(cx, &cloned_node);
    }

    /// Lets go of a source. Its picture stays until the next one is there.
    pub(crate) fn evict_source(&self, url: &ServoUrl) {
        let window = self.owner_window();
        window.layout_mut().remove_cached_image(url);
        window
            .image_cache()
            .evict_completed_image(url, window.origin().immutable(), &None);
    }

    /// <https://www.w3.org/TR/SVG11/coords.html#ViewBoxAttribute>
    pub fn ratio_from_view_box(&self, view_box: Option<&DOMString>) -> Option<f32> {
        let view_box = view_box?;

        let view_box_str = view_box.str();
        let mut iter = view_box_str
            .split(|c| char_is_whitespace(c) || c == ',')
            .filter(|part| !part.is_empty());
        let _min_x = iter.next().and_then(|string| parse_double(string).ok())?;
        let _min_y = iter.next().and_then(|string| parse_double(string).ok())?;

        let width = iter.next().and_then(|string| parse_double(string).ok())?;
        if width == 0f64 {
            return None;
        }
        let height = iter.next().and_then(|string| parse_double(string).ok())?;
        if height == 0f64 {
            return None;
        }
        if width < 0f64 || height < 0f64 {
            Console::error_to_console(
                &self.global(),
                "ViewBox does not have valid dimension".into(),
            );
            return None;
        }

        if iter.next().is_none() {
            Some(width as f32 / height as f32)
        } else {
            None
        }
    }
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        let view_box_ratio = self.unsafe_get().viewbox_ratio.get();
        SVGElementData {
            source: self
                .unsafe_get()
                .cached_serialized_data_url
                .borrow()
                .clone(),
            width,
            height,
            view_box_ratio,
            svg_id,
        }
    }
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },

            local_name!("viewBox") => {
                let viewbox_ratio = self.ratio_from_view_box(Some(&value));
                self.viewbox_ratio.set(viewbox_ratio);
                self.super_type()
                    .unwrap()
                    .parse_plain_attribute(name, value)
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(super_type) = self.super_type() {
            super_type.children_changed(cx, mutation);
        }

        self.upcast::<Node>().dirty(cx.no_gc(), NodeDamage::Other);
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        let window = self.owner_window();
        window.forget_rasterization_for(self.upcast());
        window.image_cache().evict_rasterized_image(&self.uuid);
        let source = self.cached_serialized_data_url.borrow_mut().take();
        if let Some(Ok(url)) = source {
            self.evict_source(&url);
        }
        *self.drawn_with.borrow_mut() = None;
    }
}
