/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Finds the words that the person looks for in a page, and tells the layout where to mark them.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use app_units::Au;
use euclid::Rect;
use js::context::JSContext;
use layout_api::{BoxAreaType, QueryMsg, ScrollContainerQueryFlags, TrustedNodeAddress};
use script_bindings::codegen::GenericBindings::ElementBinding::ScrollLogicalPosition;
use script_bindings::codegen::GenericBindings::WindowBinding::ScrollBehavior;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use servo_base::id::PipelineId;
use servo_base::text::{RangeAny, Utf32CodeUnits};
use style::computed_values::visibility::T as Visibility;
use style::dom::OpaqueNode;
use style_traits::CSSPixel;
use webrender_api::units::LayoutVector2D;

use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::iterators::{PrePostIteration, ShadowIncluding};
use crate::dom::node::{Node, NodeTraits};
use crate::dom::window::scrolling_box::{ScrollAxisState, ScrollRequirement};

/// A page can have a letter a million times. This many are marked before and after the current one.
const MARKED: usize = 1000;

/// A part of a text node, counted in what is shown of it.
type Part = Range<Utf32CodeUnits>;

pub struct Mark {
    pub part: Part,
    pub is_current: bool,
}

#[derive(Default)]
pub struct Found {
    marks: HashMap<OpaqueNode, Vec<Mark>>,
    /// Where the current one starts.
    current: Option<(OpaqueNode, Utf32CodeUnits)>,
}

impl Found {
    pub fn marks_in(&self, node: OpaqueNode) -> &[Mark] {
        self.marks.get(&node).map_or(&[], Vec::as_slice)
    }
}

static FOUND: Mutex<BTreeMap<PipelineId, Arc<Found>>> = Mutex::new(BTreeMap::new());

pub fn found_in(page: PipelineId) -> Option<Arc<Found>> {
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
struct Run<T> {
    range: Range<usize>,
    node: T,
}

impl<T> Run<T> {
    fn part(&self, range: &Range<usize>) -> Part {
        let count = |at: usize| Utf32CodeUnits((at - self.range.start) as u32);
        count(range.start.max(self.range.start))..count(range.end.min(self.range.end))
    }
}

/// The nodes that a range of the page's text lies in.
fn runs_of<'a, T>(runs: &'a [Run<T>], range: &Range<usize>) -> impl Iterator<Item = &'a Run<T>> {
    let first = runs.partition_point(|run| run.range.end <= range.start);
    let end = range.end;
    runs[first..]
        .iter()
        .take_while(move |run| run.range.start < end)
}

/// An element around this text node, and where in it this part of the node is.
fn place(node: &Node, part: &Part) -> Option<(DomRoot<Element>, Rect<Au, CSSPixel>)> {
    let place_in = PLACE_IN.get()?;
    node.inclusive_ancestors(ShadowIncluding::Yes)
        .filter_map(DomRoot::downcast::<Element>)
        .find_map(|element| {
            let address = element.upcast::<Node>().to_trusted_node_address();
            let place = place_in(address, node.to_opaque(), part)?;
            Some((element, place))
        })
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
    /// Marks this text everywhere in the page and moves to one of the places: with a `step` of 0 to
    /// the first from the current one or from what is in view, otherwise to the next or the last
    /// one. Returns the number of the current one, from 1, and how many there are.
    pub(crate) fn find_text(&self, cx: &mut JSContext, text: &str, step: i32) -> [u32; 2] {
        let window = self.window();
        let page = window.pipeline_id();
        let last = found_in(page).and_then(|found| found.current);
        forget(page);
        window.layout().set_needs_new_display_list();
        let wanted: Vec<char> = text.chars().map(fold).collect();
        if wanted.is_empty() {
            return [0, 0];
        }
        window.layout_reflow(cx, QueryMsg::BoxAreas);

        let (target, part, answer) = {
            let mut text = Vec::new();
            let mut runs = Vec::new();
            // Whether each element around the current node is a part of a line, and visible.
            let mut around = vec![(false, true)];
            let mut nodes = self
                .upcast::<Node>()
                .following_flat_tree_nodes_unrooted(cx.no_gc());
            let mut next = nodes.next();
            while let Some(step) = next {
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
                            text.extend(shown.chars().map(fold));
                            if text.len() > start {
                                runs.push(Run {
                                    range: start..text.len(),
                                    node,
                                });
                            }
                        }
                    },
                    PrePostIteration::Leave(node) => {
                        if node.is::<Element>() && !around.pop().is_some_and(|(is_line, _)| is_line)
                        {
                            text.push('\n');
                        }
                    },
                }
                next = nodes.next();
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
            let index = match from_last {
                Some(index) if step < 0 => index.checked_sub(1).unwrap_or(count.saturating_sub(1)),
                Some(index) if step > 0 && places.get(index).copied() == last => index + 1,
                Some(index) => index,
                None => places.partition_point(|at| {
                    let run = runs_of(&runs, &range(*at)).next();
                    run.is_some_and(|run| is_above(&run.node, &run.part(&range(*at))))
                }),
            };
            let index = if index < count { index } else { 0 };
            let Some(current) = places.get(index).copied() else {
                return [0, 0];
            };

            let mut found = Found::default();
            let marked = index.saturating_sub(MARKED)..count.min(index + MARKED);
            for at in &places[marked] {
                for run in runs_of(&runs, &range(*at)) {
                    let marks = found.marks.entry(run.node.to_opaque()).or_default();
                    marks.push(Mark {
                        part: run.part(&range(*at)),
                        is_current: *at == current,
                    });
                }
            }
            let Some(run) = runs_of(&runs, &range(current)).next() else {
                return [0, 0];
            };
            let part = run.part(&range(current));
            found.current = Some((run.node.to_opaque(), part.start));
            let mut all = FOUND.lock().unwrap_or_else(PoisonError::into_inner);
            all.insert(page, Arc::new(found));
            (
                run.node.as_rooted(),
                part,
                [index as u32 + 1, count as u32],
            )
        };

        if let Some((element, mut place)) = place(&target, &part) {
            let axis = ScrollAxisState {
                position: ScrollLogicalPosition::Center,
                requirement: ScrollRequirement::IfNotVisible,
            };
            // What the element scrolls itself moves in it, and the standard only knows its edges.
            let own = element.scrolling_box(cx, ScrollContainerQueryFlags::Inclusive);
            let node = element.upcast::<Node>();
            if let Some(own) = own.filter(|own| !own.is_viewport() && own.node() == node) {
                let moved = |offset: LayoutVector2D| -offset.map(Au::from_f32_px).cast_unit();
                let origin = node.content_box(cx).unwrap_or_default().origin.to_vector();
                let shown = place.translate(origin + moved(own.scroll_position(cx)));
                let to = own.determine_scroll_into_view_position(cx, axis, axis, shown);
                own.scroll_to(cx, to, ScrollBehavior::Instant);
                place = place.translate(moved(own.scroll_position(cx)));
            }
            element.scroll_into_view_with_options(
                cx,
                ScrollBehavior::Instant,
                axis,
                axis,
                None,
                Some(place),
            );
        }
        answer
    }
}
