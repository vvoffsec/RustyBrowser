/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Gathers the text of a page that is printed, so that it can be selected in a PDF.

use std::sync::{Arc, OnceLock};

use app_units::Au;
use euclid::{Point2D, Rect, Size2D, Vector2D};
use paint_api::display_list::PaintDisplayListInfo;
use script::printing::{Text, Word};
use servo_base::id::ScrollTreeNodeId;
use webrender_api::units::{LayoutPoint, LayoutRect};

use super::ToWebRender;
use super::clip::{ClipId, StackingContextTreeClipStore};
use super::paint_traversal::TraversalState;
use crate::fragment_tree::TextFragment;
use crate::geom::PhysicalRect;
use crate::query::transform_f32_rectangle;

#[derive(Default)]
pub(super) struct PrintedText {
    text: Text,
    /// A place in a text, in characters and in bytes. Long texts have many fragments, which mostly come
    /// in their order.
    last: Option<(Arc<OnceLock<String>>, usize, usize)>,
}

impl PrintedText {
    pub(super) fn add(
        &mut self,
        fragment: &TextFragment,
        rect: PhysicalRect<Au>,
        state: &TraversalState,
        info: &PaintDisplayListInfo,
        clips: &StackingContextTreeClipStore,
    ) {
        let alpha = fragment.style().get_inherited_text().color.alpha;
        if state.accumulated_opacity == 0.0 || alpha == 0.0 {
            return;
        }
        let in_view = |rect: LayoutRect, node: ScrollTreeNodeId| {
            let transform = info.scroll_tree.cumulative_node_to_root_transform(node);
            transform_f32_rectangle(rect.to_rect(), transform).map(|rect| rect.to_box2d())
        };
        let mut seen: Option<LayoutRect> = None;
        let mut clip = state.clip_id;
        while clip != ClipId::INVALID {
            let around = clips.get(clip);
            let Some(place) = in_view(around.rect, around.parent_scroll_node_id) else {
                return;
            };
            seen = Some(seen.map_or(place, |seen| seen.intersection_unchecked(&place)));
            clip = around.parent_clip_id;
        }
        let mut node = Some(state.spatial_id);
        while node.is_some_and(|node| node != info.root_scroll_node_id) {
            node = node.and_then(|node| info.scroll_tree.get_node(node).parent);
        }
        for (text, start, end) in fragment.words(self.letters(fragment)) {
            let place = Rect::new(
                rect.origin + Vector2D::new(start, Au(0)),
                Size2D::new(end - start, rect.height()),
            );
            let Some(place) = in_view(place.to_webrender(), state.spatial_id) else {
                continue;
            };
            if seen.is_none_or(|seen| seen.contains(place.center())) {
                self.text.words.push(Word {
                    text,
                    place,
                    is_fixed: node.is_none(),
                });
            }
        }
    }

    /// The text from the first letter of this fragment on.
    fn letters<'a>(&mut self, fragment: &'a TextFragment) -> &'a str {
        let run = &fragment.run_data;
        let all = run.text_content.get().map_or("", String::as_str);
        let first = run.character_range_in_ifc_text.start + fragment.character_range_in_dom_node.start;
        let first = first.0 as usize;
        let last = self.last.take();
        let (characters, bytes) = last
            .filter(|(text, at, _)| Arc::ptr_eq(text, &run.text_content) && *at <= first)
            .map_or((0, 0), |(_, characters, bytes)| (characters, bytes));
        let rest = &all[bytes..];
        let passed = { rest.char_indices() }
            .nth(first - characters)
            .map_or(rest.len(), |(at, _)| at);
        self.last = Some((run.text_content.clone(), first, bytes + passed));
        &rest[passed..]
    }

    pub(super) fn finish(mut self, info: &PaintDisplayListInfo) -> Text {
        let transform = { &info.scroll_tree }.cumulative_node_to_root_transform(info.root_scroll_node_id);
        let start = Rect::new(Point2D::zero(), Size2D::new(1.0, 1.0));
        let start = transform_f32_rectangle(start, transform).unwrap_or_default();
        self.text.start = LayoutPoint::new(start.origin.x, start.origin.y);
        self.text
    }
}
