/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Finds the words that the person looks for in a page, and tells the layout where to mark them.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use app_units::Au;
use euclid::{Box2D, Point2D, Rect};
use js::context::{JSContext, NoGC};
use layout_api::{BoxAreaType, QueryMsg, ScrollContainerQueryFlags, TrustedNodeAddress};
use script_bindings::codegen::GenericBindings::ElementBinding::ScrollLogicalPosition;
use script_bindings::codegen::GenericBindings::WindowBinding::ScrollBehavior;
use script_bindings::dom::UnrootedDom;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use servo_base::id::{BrowsingContextId, PipelineId};
use servo_base::text::{RangeAny, Utf32CodeUnits};
use servo_constellation_traits::finding::{Found, Place, Step};
use style::computed_values::visibility::T as Visibility;
use style::dom::OpaqueNode;
use style_traits::CSSPixel;
use webrender_api::units::LayoutVector2D;

use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::html::htmliframeelement::HTMLIFrameElement;
use crate::dom::iterators::{PrePostIteration, ShadowIncluding};
use crate::dom::node::{Node, NodeTraits};
use crate::dom::window::scrolling_box::{ScrollAxisState, ScrollRequirement};

/// A page can have a letter a million times. This many are marked before and after the current one.
const MARKED: usize = 1000;

/// A part of a text node, counted in what is shown of it.
pub(crate) type Part = Range<Utf32CodeUnits>;

#[derive(PartialEq)]
pub struct Mark {
    pub part: Part,
    pub is_current: bool,
}

#[derive(Default, PartialEq)]
pub struct Marks {
    marks: HashMap<OpaqueNode, Vec<Mark>>,
    /// Where the current one starts.
    current: Option<(OpaqueNode, Utf32CodeUnits)>,
}

fn in_view(place: Rect<Au, CSSPixel>) -> Place {
    [place.min_x(), place.min_y(), place.max_x(), place.max_y()].map(|it| it.to_f32_px())
}

impl Marks {
    pub fn marks_in(&self, node: OpaqueNode) -> &[Mark] {
        self.marks.get(&node).map_or(&[], Vec::as_slice)
    }

    /// The marks of a node have to come in the order of its text.
    pub(crate) fn add(&mut self, node: OpaqueNode, mark: Mark) {
        self.marks.entry(node).or_default().push(mark);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }
}

static FOUND: Mutex<BTreeMap<PipelineId, Arc<Marks>>> = Mutex::new(BTreeMap::new());

pub fn found_in(page: PipelineId) -> Option<Arc<Marks>> {
    let found = FOUND.lock().unwrap_or_else(PoisonError::into_inner);
    found.get(&page).cloned()
}

pub fn forget(page: PipelineId) {
    let mut found = FOUND.lock().unwrap_or_else(PoisonError::into_inner);
    found.remove(&page);
}

/// Where a part of a text node is, from the place where the content of this element around it begins.
/// Nothing if the element has no box of its own, or several. The layout sets this, because it depends
/// on this crate and not the other way around.
pub static PLACE_IN: OnceLock<PlaceIn> = OnceLock::new();
type PlaceIn = fn(TrustedNodeAddress, OpaqueNode, &Part) -> Option<Rect<Au, CSSPixel>>;

/// Letters that count as the same become the same, each one still a single letter.
fn fold(letter: char) -> char {
    match letter {
        '‘' | '’' => '\'',
        '“' | '”' => '"',
        _ if letter.is_whitespace() => ' ',
        _ => {
            let mut small = letter.to_lowercase();
            match (small.next(), small.next()) {
                (Some(small), None) => small,
                _ => letter,
            }
        },
    }
}

/// Where `wanted` starts in `text`, without any that overlap.
fn places(text: &[char], wanted: &[char]) -> Vec<usize> {
    let mut places = Vec::new();
    let mut at = 0;
    while at + wanted.len() <= text.len() {
        if text[at..].starts_with(wanted) {
            places.push(at);
            at += wanted.len();
        } else {
            at += 1;
        }
    }
    places
}

/// What a text node shows, as a part of the text of the page.
pub(crate) struct Run<T> {
    pub(crate) range: Range<usize>,
    pub(crate) node: T,
}

impl<T> Run<T> {
    pub(crate) fn part(&self, range: &Range<usize>) -> Part {
        let count = |at: usize| Utf32CodeUnits((at - self.range.start) as u32);
        count(range.start.max(self.range.start))..count(range.end.min(self.range.end))
    }
}

/// The nodes that a range of the page's text lies in.
pub(crate) fn runs_of<'a, T>(
    runs: &'a [Run<T>],
    range: &Range<usize>,
) -> impl Iterator<Item = &'a Run<T>> {
    let first = runs.partition_point(|run| run.range.end <= range.start);
    let end = range.end;
    runs[first..]
        .iter()
        .take_while(move |run| run.range.start < end)
}

/// An element around this text node, and where in it this part of the node is.
pub(crate) fn place(node: &Node, part: &Part) -> Option<(DomRoot<Element>, Rect<Au, CSSPixel>)> {
    let place_in = PLACE_IN.get()?;
    node.inclusive_ancestors(ShadowIncluding::Yes)
        .filter_map(DomRoot::downcast::<Element>)
        .find_map(|element| {
            let address = element.upcast::<Node>().to_trusted_node_address();
            let place = place_in(address, node.to_opaque(), part)?;
            Some((element, place))
        })
}

/// The same place, as the page sees it.
pub(crate) fn in_page(
    cx: &mut JSContext,
    element: &Element,
    place: Rect<Au, CSSPixel>,
) -> Rect<Au, CSSPixel> {
    let node = element.upcast::<Node>();
    let origin = node.content_box(cx).unwrap_or_default().origin.to_vector();
    let own = element.scrolling_box(cx, ScrollContainerQueryFlags::Inclusive);
    let own = own.filter(|own| !own.is_viewport() && own.node() == node);
    let scrolled = own.map_or(LayoutVector2D::zero(), |own| own.scroll_position(cx));
    place.translate(origin - scrolled.map(Au::from_f32_px).cast_unit())
}

/// Scrolls to a place in this element, given as the page sees it, unless it can be seen already.
/// Returns where the page sees it then.
pub(crate) fn scroll_to(
    cx: &mut JSContext,
    element: &Element,
    mut place: Rect<Au, CSSPixel>,
    position: ScrollLogicalPosition,
) -> Rect<Au, CSSPixel> {
    let axis = ScrollAxisState {
        position,
        requirement: ScrollRequirement::IfNotVisible,
    };
    let node = element.upcast::<Node>();
    // What the element scrolls itself moves in it, and the standard only knows its edges.
    let own = element.scrolling_box(cx, ScrollContainerQueryFlags::Inclusive);
    if let Some(own) = own.filter(|own| !own.is_viewport() && own.node() == node) {
        let before = own.scroll_position(cx);
        let to = own.determine_scroll_into_view_position(cx, axis, axis, place);
        own.scroll_to(cx, to, ScrollBehavior::Instant);
        let moved = before - own.scroll_position(cx);
        place = place.translate(moved.map(Au::from_f32_px).cast_unit());
    }
    let origin = |cx: &mut JSContext| node.content_box(cx).unwrap_or_default().origin.to_vector();
    let place = place.translate(-origin(cx));
    element.scroll_into_view_with_options(
        cx,
        ScrollBehavior::Instant,
        axis,
        axis,
        None,
        Some(place),
    );
    place.translate(origin(cx))
}

/// What this node and everything in it show, with a new line around each block, and which parts of it
/// belong to which text node. It ends after `longest` letters.
pub(crate) fn shown_text<'a>(
    root: &Node,
    no_gc: &'a NoGC,
    longest: usize,
) -> (Vec<char>, Vec<Run<UnrootedDom<'a, Node>>>) {
    let mut text = Vec::new();
    let mut runs = Vec::new();
    // Whether each element around the current node is a part of a line, and visible.
    let mut around = vec![(false, true)];
    let mut nodes = root.following_flat_tree_nodes_unrooted(no_gc);
    let mut next = nodes.next();
    while let Some(step) = next.filter(|_| text.len() <= longest) {
        next = None;
        match step {
            PrePostIteration::Enter(node) => {
                if let Some(element) = node.downcast::<Element>() {
                    let style = element.style_without_reflow();
                    let style = style.filter(|style| !style.get_box().display.is_none());
                    let is_in_line = style
                        .as_ref()
                        .is_some_and(|style| style.get_box().display.is_line_participant());
                    around.push((
                        is_in_line,
                        style.as_ref().is_some_and(|style| {
                            style.get_inherited_box().visibility == Visibility::Visible
                        }),
                    ));
                    if !is_in_line {
                        text.push('\n');
                    }
                    if style.is_none() {
                        next = nodes.next_skipping_subtree();
                        continue;
                    }
                } else if around.last().is_some_and(|(_, is_visible)| *is_visible) &&
                    let Some(shown) = node
                        .downcast::<CharacterData>()
                        .and_then(|data| data.rendered_text(RangeAny::new(None, None)))
                {
                    let start = text.len();
                    text.extend(shown.chars());
                    if text.len() > start {
                        runs.push(Run {
                            range: start..text.len(),
                            node,
                        });
                    }
                }
            },
            PrePostIteration::Leave(node) => {
                if node.is::<Element>() && !around.pop().is_some_and(|(is_line, _)| is_line) {
                    text.push('\n');
                }
                if *node == root {
                    break;
                }
            },
        }
        next = nodes.next();
    }
    (text, runs)
}

/// Whether this is above the part of the page that can be seen.
fn is_above(node: &Node, part: &Part) -> bool {
    place(node, part).is_some_and(|(element, place)| {
        let window = element.owner_window();
        let area = BoxAreaType::Content;
        let around = window.box_area_query_without_reflow(element.upcast(), area, false);
        let around = around.unwrap_or_default();
        let mut end = around.origin.y + place.max_y();
        // An element that scrolls doesn't show anything below its own end.
        let style = element.style_without_reflow();
        if style.is_some_and(|style| style.get_box().get_overflow_y().is_scrollable()) {
            end = end.min(around.max_y());
        }
        end <= Au(0)
    })
}

impl Document {
    /// Marks this text everywhere in the page and moves to one of the places.
    pub(crate) fn find_text(&self, cx: &mut JSContext, text: &str, step: Step) -> Found {
        let window = self.window();
        let page = window.pipeline_id();
        let last = found_in(page).and_then(|found| found.current);
        forget(page);
        window.layout().set_needs_new_display_list();
        let wanted: Vec<char> = text.chars().map(fold).collect();
        if wanted.is_empty() {
            return Found::default();
        }
        window.layout_reflow(cx, QueryMsg::BoxAreas);
        let is_hidden = |frame: &DomRoot<HTMLIFrameElement>| {
            let area = BoxAreaType::Content;
            let place = window.box_area_query_without_reflow(frame.upcast(), area, false);
            let style = frame.upcast::<Element>().style_without_reflow();
            let is_seen =
                style.is_some_and(|it| it.get_inherited_box().visibility == Visibility::Visible);
            !is_seen || place.is_none_or(|place| place.is_empty())
        };
        let frames = self.iframes().iter().filter(is_hidden);
        let hidden = frames.filter_map(|frame| frame.browsing_context_id()).collect();

        let (target, part, mut answer) = {
            let (mut text, runs) = shown_text(self.upcast(), cx.no_gc(), usize::MAX);
            // Nobody looks for the ends of blocks, which are in no node.
            for run in &runs {
                for letter in &mut text[run.range.clone()] {
                    *letter = fold(*letter);
                }
            }

            let places = places(&text, &wanted);
            let range = |at: usize| at..at + wanted.len();
            let start_of = |(node, start): (OpaqueNode, Utf32CodeUnits)| {
                let run = runs.iter().find(|run| run.node.to_opaque() == node)?;
                Some(run.range.start + start.0 as usize)
            };
            let count = places.len();
            let last = last.and_then(start_of);
            let from_last = last.map(|last| places.partition_point(|place| *place < last));
            let in_view = || {
                places.partition_point(|at| {
                    let run = runs_of(&runs, &range(*at)).next();
                    run.is_some_and(|run| is_above(&run.node, &run.part(&range(*at))))
                })
            };
            let index = match (step, from_last) {
                (Step::Stay, _) => None,
                (Step::First, _) => Some(0),
                (Step::Last, _) => count.checked_sub(1),
                (Step::Back, Some(index)) => index.checked_sub(1),
                (Step::Next, Some(index)) if places.get(index).copied() == last => Some(index + 1),
                (_, Some(index)) => Some(index),
                (_, None) => Some(in_view()),
            };
            let current = index.and_then(|index| places.get(index).copied());

            let mut found = Marks::default();
            let index = index.unwrap_or(0).min(count);
            let marked = index.saturating_sub(MARKED)..count.min(index + MARKED);
            for at in &places[marked] {
                for run in runs_of(&runs, &range(*at)) {
                    let marks = found.marks.entry(run.node.to_opaque()).or_default();
                    marks.push(Mark {
                        part: run.part(&range(*at)),
                        is_current: Some(*at) == current,
                    });
                }
            }
            let run = current.and_then(|at| Some((runs_of(&runs, &range(at)).next()?, range(at))));
            let target = run.map(|(run, range)| (run.node.as_rooted(), run.part(&range)));
            if let Some((node, part)) = &target {
                found.current = Some((node.to_opaque(), part.start));
            }
            let mut all = FOUND.lock().unwrap_or_else(PoisonError::into_inner);
            all.insert(page, Arc::new(found));
            let mut answer = Found {
                count: count as u32,
                hidden,
                ..Found::default()
            };
            let Some((target, part)) = target else {
                return answer;
            };
            answer.number = index as u32 + 1;
            (target, part, answer)
        };

        if let Some((element, place)) = place(&target, &part) {
            let place = in_page(cx, &element, place);
            let position = ScrollLogicalPosition::Center;
            answer.place = Some(in_view(scroll_to(cx, &element, place, position)));
        }
        answer
    }

    /// Moves to a place in this frame, as the page there sees it. Returns where that is then.
    pub(crate) fn show_in_frame(
        &self,
        cx: &mut JSContext,
        frame: BrowsingContextId,
        place: Place,
    ) -> Option<Place> {
        let frame = self.iframes().element(frame)?;
        let element = frame.upcast::<Element>();
        let size = element.upcast::<Node>().content_box(cx)?.size;
        let [left, top, right, bottom] = place.map(Au::from_f32_px);
        let corner = |x: Au, y: Au| {
            let zero = Au(0);
            Point2D::new(x.min(size.width).max(zero), y.min(size.height).max(zero))
        };
        let place = Box2D::new(corner(left, top), corner(right, bottom)).to_rect();
        let origin = element.upcast::<Node>().content_box(cx)?.origin;
        let place = place.translate(origin.to_vector());
        let position = ScrollLogicalPosition::Center;
        Some(in_view(scroll_to(cx, element, place, position)))
    }
}
