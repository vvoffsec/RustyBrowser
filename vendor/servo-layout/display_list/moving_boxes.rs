/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Boxes that an animation moves or fades. As long as nothing else changes, the renderer gets their
//! new places instead of a new display list.

use std::sync::Arc;

use app_units::Au;
use malloc_size_of_derive::MallocSizeOf;
use paint_api::display_list::{MOST_MOVING, MovedBoxes, SpatialTreeNodeInfo, moving_key};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::id::ScrollTreeNodeId;
use style::animation::{AnimationSetKey, DocumentAnimationSet};
use style::data::ElementStyles;
use style::dom::OpaqueNode;
use style::selector_parser::{PseudoElement, RestyleDamage};
use webrender_api::{PipelineId, PropertyBindingKey};

use super::StackingContextTree;
use crate::fragment_tree::{BoxFragment, FragmentTree};
use crate::geom::{PhysicalRect, PhysicalVec};

/// What a restyle changed, as far as only animations moved or faded something.
#[derive(Default)]
pub(crate) struct Moves {
    /// The parts of each element, until its damage is found.
    expected: FxHashMap<OpaqueNode, Vec<Option<PseudoElement>>>,
    found: Vec<AnimationSetKey>,
    has_other_damage: bool,
}

impl Moves {
    pub(crate) fn expect(&mut self, node: OpaqueNode, old: &ElementStyles, new: &ElementStyles) {
        if let Some(parts) = moved_parts(old, new) {
            self.expected.insert(node, parts);
        }
    }

    pub(crate) fn found_damage(&mut self, node: OpaqueNode) {
        match self.expected.remove(&node) {
            Some(parts) => self
                .found
                .extend(parts.into_iter().map(|part| AnimationSetKey::new(node, part))),
            None => self.has_other_damage = true,
        }
    }

    /// Everything that changed, unless something else did than places and opacities.
    pub(crate) fn all(self) -> Option<Vec<AnimationSetKey>> {
        let is_all =
            !self.has_other_damage && self.expected.is_empty() && !self.found.is_empty();
        is_all.then_some(self.found)
    }
}

/// The parts of an element that moved or faded, or nothing if anything else changed.
fn moved_parts(old: &ElementStyles, new: &ElementStyles) -> Option<Vec<Option<PseudoElement>>> {
    let pseudos = old.pseudos.as_array().iter().zip(new.pseudos.as_array());
    let pseudos = pseudos
        .enumerate()
        .map(|(index, (old, new))| (Some(PseudoElement::from_eager_index(index)), old, new));
    let mut parts = Vec::new();
    for (part, old, new) in std::iter::once((None, &old.primary, &new.primary)).chain(pseudos) {
        match (old, new) {
            (None, None) => {},
            (Some(old), Some(new)) => {
                if RestyleDamage::has_moved(old, new)? {
                    parts.push(part);
                }
            },
            _ => return None,
        }
    }
    Some(parts)
}

#[derive(MallocSizeOf)]
pub(crate) struct MovingBox {
    #[conditional_malloc_size_of]
    fragment: Arc<BoxFragment>,
    containing_block: PhysicalRect<Au>,
    place: Place,
    fade: Fade,
    /// The number of its opacity in the display list, if it's drawn there.
    pub opacity: Option<usize>,
}

/// Only boxes that aren't wholly opaque have a number in the display list, and a page has painted
/// something once it isn't wholly transparent.
#[derive(MallocSizeOf, PartialEq)]
enum Fade {
    Opaque,
    Partly,
    Transparent,
}

impl Fade {
    fn of(fragment: &BoxFragment) -> Self {
        match fragment.style().get_effects().opacity {
            1.0 => Self::Opaque,
            0.0 => Self::Transparent,
            _ => Self::Partly,
        }
    }
}

#[derive(MallocSizeOf)]
enum Place {
    Untransformed,
    Transformed(ScrollTreeNodeId),
    /// It has a transform that can't be undone, such as `scale(0)`. Neither it nor anything in it
    /// is in the display list.
    Hidden,
}

/// A box that scrolls, whose size depends on what moves in it.
#[derive(MallocSizeOf)]
struct ScrollBox {
    #[conditional_malloc_size_of]
    fragment: Arc<BoxFragment>,
    offset: PhysicalVec<Au>,
    node: ScrollTreeNodeId,
}

/// All of the boxes with a running animation, and what they could change.
#[derive(Default, MallocSizeOf)]
pub(crate) struct MovingBoxes {
    #[ignore_malloc_size_of = "Small"]
    animated: FxHashSet<AnimationSetKey>,
    #[ignore_malloc_size_of = "Small, and the fragments are counted in the fragment tree"]
    boxes: FxHashMap<AnimationSetKey, MovingBox>,
    /// Those in more than one piece, or over the limit. They need a new display list.
    #[ignore_malloc_size_of = "Small"]
    split: FxHashSet<AnimationSetKey>,
    scroll_boxes: Vec<ScrollBox>,
    /// How many have a reference frame that may move.
    frames: usize,
}

impl MovingBoxes {
    pub(crate) fn new(animations: &DocumentAnimationSet) -> Self {
        let sets = animations.sets.read();
        let animated = sets
            .iter()
            .filter(|(_, set)| set.needs_animation_ticks())
            .map(|(key, _)| key.clone())
            .collect();
        Self {
            animated,
            ..Default::default()
        }
    }

    /// Whether a new reference frame for this box may move without a new display list.
    pub(crate) fn add_frame(&mut self, fragment: &BoxFragment) -> bool {
        let may_move = self.frames < MOST_MOVING && self.key(fragment).is_some();
        self.frames += usize::from(may_move);
        may_move
    }

    fn key(&self, fragment: &BoxFragment) -> Option<AnimationSetKey> {
        if self.animated.is_empty() {
            return None;
        }
        let tag = fragment.base.tag?;
        let key = AnimationSetKey::new(tag.node, tag.pseudo_element_chain.primary);
        let is_part = tag.pseudo_element_chain.secondary.is_none() && self.animated.contains(&key);
        is_part.then_some(key)
    }

    /// Whether one of these animations has started or ended since the tree was built.
    pub(crate) fn are_outdated(
        &self,
        keys: &[AnimationSetKey],
        animations: &DocumentAnimationSet,
    ) -> bool {
        let sets = animations.sets.read();
        keys.iter().any(|key| {
            let is_running = sets.get(key).is_some_and(|set| set.needs_animation_ticks());
            is_running != self.animated.contains(key)
        })
    }

    /// Returns the key of the opacity of a box, which gets this number, unless it needs a new display
    /// list each time.
    pub(crate) fn number_opacity(
        &mut self,
        fragment: &BoxFragment,
        page: PipelineId,
        number: usize,
    ) -> Option<PropertyBindingKey<f32>> {
        let key = self.key(fragment)?;
        if self.split.contains(&key) {
            return None;
        }
        let moving_box = self.boxes.get_mut(&key)?;
        let binding = moving_key(page, number).filter(|_| number < MOST_MOVING);
        if binding.is_some() {
            moving_box.opacity = Some(number);
        } else {
            self.split.insert(key);
        }
        binding
    }

    /// For a new display list, which can come without a new tree.
    pub(crate) fn forget_opacities(&mut self) {
        for moving_box in self.boxes.values_mut() {
            moving_box.fade = Fade::of(&moving_box.fragment);
            moving_box.opacity = None;
        }
    }

    pub(crate) fn add_scroll_box(
        &mut self,
        fragment: &Arc<BoxFragment>,
        offset: PhysicalVec<Au>,
        node: ScrollTreeNodeId,
    ) {
        if !self.animated.is_empty() {
            self.scroll_boxes.push(ScrollBox {
                fragment: fragment.clone(),
                offset,
                node,
            });
        }
    }

    /// `node` is the reference frame of the box. A box with a transform has none if it's hidden.
    pub(crate) fn add(
        &mut self,
        fragment: &Arc<BoxFragment>,
        containing_block: PhysicalRect<Au>,
        has_transform: bool,
        node: Option<ScrollTreeNodeId>,
    ) {
        let Some(key) = self.key(fragment) else {
            return;
        };
        let place = match (has_transform, node) {
            (false, _) => Place::Untransformed,
            (true, Some(node)) => Place::Transformed(node),
            (true, None) => Place::Hidden,
        };
        let moving_box = MovingBox {
            fade: Fade::of(fragment),
            fragment: fragment.clone(),
            containing_block,
            place,
            opacity: None,
        };
        if self.boxes.insert(key.clone(), moving_box).is_some() {
            self.split.insert(key);
        }
    }
}

impl StackingContextTree {
    /// Moves these boxes. Returns false if that needs a new display list, and a new tree with it.
    pub(crate) fn move_boxes(
        &mut self,
        keys: &[AnimationSetKey],
        fragment_tree: &FragmentTree,
    ) -> bool {
        let moving = &self.moving_boxes;
        let scroll_tree = &mut self.paint_info.scroll_tree;
        let mut moves = Vec::new();
        for key in keys {
            if moving.split.contains(key) {
                return false;
            }
            let Some(moving_box) = moving.boxes.get(key) else {
                return false;
            };
            let fragment = &moving_box.fragment;
            if Fade::of(fragment) != moving_box.fade {
                return false;
            }
            let transform = fragment
                .transform_reference_frame_data_if_necessary(&moving_box.containing_block)
                .map(|data| data.transform);
            let is_moved = match (&moving_box.place, transform) {
                (Place::Untransformed, None) => true,
                (Place::Transformed(node), Some(transform)) => {
                    moves.push((*node, transform));
                    transform.is_invertible()
                },
                (Place::Hidden, Some(transform)) => !transform.is_invertible(),
                _ => false,
            };
            if !is_moved {
                return false;
            }
        }
        if !scroll_tree.move_reference_frames(moves) {
            return false;
        }

        // How far something scrolls is in the display list.
        let is_as_large = |node: ScrollTreeNodeId, size| {
            matches!(
                &scroll_tree.get_node(node).info,
                SpatialTreeNodeInfo::Scroll(info) if info.content_rect == size
            )
        };
        let page = Self::scroll_area(fragment_tree);
        is_as_large(self.paint_info.root_scroll_node_id, page) &&
            moving.scroll_boxes.iter().all(|scroll_box| {
                let area = scroll_box
                    .fragment
                    .with_style()
                    .scroll_area(scroll_box.offset);
                is_as_large(scroll_box.node, area)
            })
    }

    /// Where the moving boxes of the last display list are now.
    pub(crate) fn moved_boxes(&self) -> MovedBoxes {
        let nodes = self.paint_info.scroll_tree.nodes.iter().enumerate();
        let transforms = nodes
            .filter_map(|(index, node)| match &node.info {
                SpatialTreeNodeInfo::ReferenceFrame(frame) if frame.is_moving => Some((
                    ScrollTreeNodeId { index },
                    *frame.transform.to_transform(),
                )),
                _ => None,
            })
            .collect();
        let boxes = self.moving_boxes.boxes.values();
        let mut opacities: Vec<_> = boxes
            .filter_map(|moving_box| {
                let opacity = moving_box.fragment.style().get_effects().opacity;
                Some((moving_box.opacity?, opacity))
            })
            .collect();
        opacities.sort_unstable_by_key(|(index, _)| *index);
        MovedBoxes {
            epoch: self.paint_info.epoch,
            transforms,
            opacities,
        }
    }
}
