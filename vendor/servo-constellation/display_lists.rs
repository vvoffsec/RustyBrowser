/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Checks a display list by itself: that it's whole, and that it only names what it defines.
//! What it names from elsewhere, such as images, is for [`crate::paint_messages`] to check.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use embedder_traits::ViewportDetails;
use euclid::{Box2D, Point2D, SideOffsets2D, Size2D, Vector2D};
use paint_api::display_list::{
    MOST_MOVING, MovedBoxes, PaintDisplayListInfo, ScrollTree, SpatialTreeNodeInfo, moving_key,
};
use servo_base::id::PipelineId as PageId;
use webrender_api::{
    BorderDetails, BorderRadius, BuiltDisplayList, ClipChainId, ClipId, CommonItemProperties,
    DisplayItem, ExternalScrollId, FilterOp, FontInstanceKey, ImageKey, NinePatchBorder,
    NinePatchBorderSource, PipelineId, PrimitiveFlags, PropertyBinding, PropertyBindingKey,
    RasterSpace, ReferenceFrameKind, ReferenceTransformBinding, Shadow, SpatialId, SpatialTreeItem,
    StackingContextFlags,
};

type Refused = &'static str;

/// How deep effects can be nested. WebRender needs stack space for each level.
pub(crate) const MOST_EFFECTS: usize = 500;
/// How deep scroll frames and transforms can be nested.
pub(crate) const MOST_SPACES: usize = 2000;
/// How deep clips can be nested. Drawing takes time for each level.
const MOST_CLIPS: usize = 1000;
/// WebRender keeps the colors of a gradient in one row of a texture, which has room for 720.
const MOST_COLORS: usize = 700;
/// The largest side of a border image.
const MOST_PIXELS: i32 = 1 << 28;

const UNKNOWN_SPACE: Refused = "a display list names a space that it doesn't define";
const UNKNOWN_CLIP: Refused = "a display list names a clip that it doesn't define";
const NOT_A_NUMBER: Refused = "a display list has a position that isn't a number";
const NOT_FROM_LAYOUT: Refused = "a display list has something that pages don't use";
const UNBALANCED: Refused = "a display list opens and closes things in the wrong order";
const CUT_OFF: Refused = "a display list is cut off";
const TOO_DEEP: Refused = "a display list is nested too deep";
const TOO_MANY_COLORS: Refused = "a gradient has too many colors";
const BAD_SCROLL_TREE: Refused = "a display list has a broken scroll tree";
const TOO_MANY_MOVING: Refused = "a display list names too many things as moving";
const NOT_MOVING: Refused = "it moves something that the display list doesn't name as moving";

/// How deep something is nested.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Depth {
    pub(crate) effects: usize,
    pub(crate) spaces: usize,
}

impl Depth {
    pub(crate) fn plus(self, other: Self) -> Self {
        Self {
            effects: self.effects + other.effects,
            spaces: self.spaces + other.spaces,
        }
    }

    pub(crate) fn max(self, other: Self) -> Self {
        Self {
            effects: self.effects.max(other.effects),
            spaces: self.spaces.max(other.spaces),
        }
    }

    pub(crate) fn is_too_deep(self) -> bool {
        self.effects > MOST_EFFECTS || self.spaces > MOST_SPACES
    }
}

/// What a display list draws that comes from elsewhere.
#[derive(Debug, Default)]
pub(crate) struct Drawing {
    /// The pages in frames, and how deep each one is.
    pub(crate) frames: Vec<(PipelineId, Depth)>,
    pub(crate) images: HashSet<ImageKey>,
    pub(crate) fonts: HashSet<FontInstanceKey>,
    pub(crate) depth: Depth,
    pub(crate) moving: Moving,
}

/// What a page may move or fade without a new display list.
#[derive(Debug, Default)]
pub(crate) struct Moving {
    /// The transforms, by their places in the scroll tree, in order.
    transforms: Vec<usize>,
    /// How many opacities.
    opacities: usize,
}

impl Moving {
    /// Each value has to be for a place that the display list names as moving, and has the same
    /// limits as in the display list. In order means that there is only one for each place.
    pub(crate) fn check(&self, boxes: &MovedBoxes) -> Result<(), Refused> {
        let transforms = &boxes.transforms;
        let opacities = &boxes.opacities;
        ensure(
            transforms.is_sorted_by(|(one, _), (next, _)| one.index < next.index)
                && transforms
                    .iter()
                    .all(|(id, _)| self.transforms.binary_search(&id.index).is_ok())
                && opacities.is_sorted_by(|(one, _), (next, _)| one < next)
                && opacities.iter().all(|(index, _)| *index < self.opacities),
            NOT_MOVING,
        )?;
        ensure(
            transforms
                .iter()
                .all(|(_, transform)| finite(&transform.to_array()))
                && opacities.iter().all(|(_, value)| is_opacity(*value)),
            NOT_A_NUMBER,
        )
    }
}

/// Checks a display list, and returns what it draws.
pub(crate) fn check(
    info: &PaintDisplayListInfo,
    list: &BuiltDisplayList,
) -> Result<Drawing, Refused> {
    check_info(info)?;
    // It counts the time between these.
    let (start, finish, _) = list.times();
    if start > finish {
        return Err("a display list has times in the wrong order");
    }
    // Reading a display list that is cut off panics.
    catch_unwind(AssertUnwindSafe(|| {
        let mut checker = Checker::new(info.pipeline_id);
        checker.spaces(list)?;
        let nodes = &info.scroll_tree.nodes;
        let moving = nodes.iter().enumerate().filter_map(|(index, node)| {
            matches!(&node.info, SpatialTreeNodeInfo::ReferenceFrame(frame) if frame.is_moving)
                .then_some(index)
        });
        ensure(
            checker.spaces.len() == nodes.len()
                && moving.eq(checker.drawing.moving.transforms.iter().copied()),
            BAD_SCROLL_TREE,
        )?;
        // Both describe the same nodes.
        let is_as_deep = nodes.iter().zip(&checker.spaces).all(|(node, depth)| {
            let parent = node.parent.map_or(0, |parent| checker.spaces[parent.index]);
            *depth == parent + 1
        });
        ensure(is_as_deep, BAD_SCROLL_TREE)?;
        checker.items(list)?;
        Ok(checker.drawing)
    }))
    .unwrap_or(Err(CUT_OFF))
}

/// Whether a page can be shown like this. The page code can't go on with other numbers.
pub(crate) fn can_exist(details: &ViewportDetails) -> bool {
    finite_size(details.size)
        && finite_size(details.device_size)
        && (0.01..=100.0).contains(&details.hidpi_scale_factor.get())
}

fn check_info(info: &PaintDisplayListInfo) -> Result<(), Refused> {
    ensure(finite_size(info.content_size), NOT_A_NUMBER)?;
    ensure(
        can_exist(&info.viewport_details),
        "a display list is for a screen that can't exist",
    )?;
    if let Some((key, _)) = info.caret_property_binding {
        ensure(key == caret_key(info.pipeline_id)?, NOT_FROM_LAYOUT)?;
    }
    check_scroll_tree(&info.scroll_tree, info.pipeline_id)?;
    ensure(
        info.root_reference_frame_id.index == 0 && info.root_scroll_node_id.index == 1,
        BAD_SCROLL_TREE,
    )?;
    ensure(
        info.iframes
            .values()
            .all(|(space, rect)| space.index < info.scroll_tree.nodes.len() && finite_rect(rect)),
        BAD_SCROLL_TREE,
    )
}

/// The browser follows the parents and the children of each node, so it must be a real tree.
fn check_scroll_tree(tree: &ScrollTree, page: PipelineId) -> Result<(), Refused> {
    let nodes = &tree.nodes;
    for (index, node) in nodes.iter().enumerate() {
        let parent = node.parent.map(|parent| parent.index);
        ensure(
            parent.map_or(index == 0, |parent| parent < index),
            BAD_SCROLL_TREE,
        )?;
        ensure(
            node.webrender_id == Some(SpatialId::new(index, page)),
            BAD_SCROLL_TREE,
        )?;
        let mut last = index;
        for child in &node.children {
            let is_next = child.index > last;
            let parent = nodes.get(child.index).and_then(|child| child.parent);
            ensure(
                is_next && parent.is_some_and(|parent| parent.index == index),
                BAD_SCROLL_TREE,
            )?;
            last = child.index;
        }
        let is_finite = match &node.info {
            SpatialTreeNodeInfo::ReferenceFrame(frame) => {
                ensure(index != 1, BAD_SCROLL_TREE)?;
                check_kind(&frame.kind, page)?;
                finite_point(frame.origin)
                    && finite_point(frame.frame_origin_for_query)
                    && finite(&frame.transform.to_transform().to_array())
            }
            SpatialTreeNodeInfo::Scroll(scroll) => {
                ensure(index != 0 && scroll.external_id.1 == page, BAD_SCROLL_TREE)?;
                finite_rect(&scroll.content_rect)
                    && finite_rect(&scroll.clip_rect)
                    && finite_vector(scroll.offset)
            }
            SpatialTreeNodeInfo::Sticky(sticky) => {
                ensure(index > 1, BAD_SCROLL_TREE)?;
                finite_rect(&sticky.frame_rect) && finite_margins(&sticky.margins)
            }
        };
        ensure(is_finite, NOT_A_NUMBER)?;
    }
    ensure(nodes.len() >= 2, BAD_SCROLL_TREE)
}

fn check_kind(kind: &ReferenceFrameKind, page: PipelineId) -> Result<(), Refused> {
    match kind {
        ReferenceFrameKind::Perspective {
            scrolling_relative_to: Some(ExternalScrollId(_, owner)),
        } => ensure(*owner == page, UNKNOWN_SPACE),
        ReferenceFrameKind::Perspective { .. } => Ok(()),
        // Layout makes no promises about what it does.
        kind => ensure(*kind == ReferenceFrameKind::default(), NOT_FROM_LAYOUT),
    }
}

/// The key of the only color that the browser animates by itself.
fn caret_key<T>(page: PipelineId) -> Result<PropertyBindingKey<T>, Refused> {
    let page = page_id(page).ok_or(NOT_FROM_LAYOUT)?;
    Ok(PropertyBindingKey::new(page.into()))
}

/// The conversion of Servo panics for ids that can't exist.
pub(crate) fn page_id(id: PipelineId) -> Option<PageId> {
    use servo_base::id::{Index, PipelineNamespaceId};
    Some(PageId {
        namespace_id: PipelineNamespaceId(id.0),
        index: Index::new(id.1).ok()?,
    })
}

struct Checker {
    page: PipelineId,
    /// How deep each space is that the display list defines.
    spaces: Vec<usize>,
    clips: usize,
    /// How deep each clip chain is.
    clip_chains: Vec<usize>,
    /// How many levels each open stacking context adds.
    contexts: Vec<usize>,
    effects: usize,
    drawing: Drawing,
}

impl Checker {
    fn new(page: PipelineId) -> Self {
        Self {
            page,
            // Each page has these two.
            spaces: vec![1, 2],
            clips: 1,
            clip_chains: Vec::new(),
            contexts: Vec::new(),
            effects: 0,
            drawing: Drawing {
                depth: Depth {
                    effects: 0,
                    spaces: 2,
                },
                ..Default::default()
            },
        }
    }

    fn spaces(&mut self, list: &BuiltDisplayList) -> Result<(), Refused> {
        let mut result = Ok(());
        list.iter_spatial_tree(|item| {
            if result.is_ok() {
                result = self.define_space(item);
            }
        });
        result
    }

    fn define_space(&mut self, item: &SpatialTreeItem) -> Result<(), Refused> {
        let (id, parent, is_finite) = match item {
            SpatialTreeItem::ScrollFrame(frame) => {
                ensure(frame.external_id.1 == self.page, UNKNOWN_SPACE)?;
                (
                    frame.scroll_frame_id,
                    frame.parent_space,
                    finite_rect(&frame.content_rect)
                        && finite_rect(&frame.frame_rect)
                        && finite_vector(frame.external_scroll_offset),
                )
            }
            SpatialTreeItem::ReferenceFrame(frame) => {
                let ReferenceTransformBinding::Static { binding } = frame.reference_frame.transform
                else {
                    return Err(NOT_FROM_LAYOUT);
                };
                let transform = match binding {
                    PropertyBinding::Value(transform) => transform,
                    PropertyBinding::Binding(key, transform) => {
                        let index = self.spaces.len();
                        ensure(moving_key(self.page, index) == Some(key), NOT_FROM_LAYOUT)?;
                        let transforms = &mut self.drawing.moving.transforms;
                        ensure(transforms.len() < MOST_MOVING, TOO_MANY_MOVING)?;
                        transforms.push(index);
                        transform
                    }
                };
                check_kind(&frame.reference_frame.kind, self.page)?;
                (
                    frame.reference_frame.id,
                    frame.parent_spatial_id,
                    finite_point(frame.origin) && finite(&transform.to_array()),
                )
            }
            SpatialTreeItem::StickyFrame(frame) => {
                ensure(frame.transform.is_none(), NOT_FROM_LAYOUT)?;
                (
                    frame.id,
                    frame.parent_spatial_id,
                    finite_rect(&frame.bounds)
                        && finite_margins(&frame.margins)
                        && finite_vector(frame.previously_applied_offset),
                )
            }
            SpatialTreeItem::Invalid => return Err(CUT_OFF),
        };
        ensure(is_finite, NOT_A_NUMBER)?;
        ensure(
            id == SpatialId::new(self.spaces.len(), self.page),
            UNKNOWN_SPACE,
        )?;
        let depth = self.space(parent)? + 1;
        self.spaces.push(depth);
        self.reach(Depth {
            effects: 0,
            spaces: depth,
        })
    }

    fn reach(&mut self, depth: Depth) -> Result<(), Refused> {
        self.drawing.depth = self.drawing.depth.max(depth);
        ensure(!depth.is_too_deep(), TOO_DEEP)
    }

    /// Returns how deep a space is.
    fn space(&self, id: SpatialId) -> Result<usize, Refused> {
        self.spaces
            .get(id.0)
            .filter(|_| id.pipeline_id() == self.page)
            .copied()
            .ok_or(UNKNOWN_SPACE)
    }

    /// Returns how deep a clip chain is.
    fn clip_chain(&self, id: ClipChainId) -> Result<usize, Refused> {
        usize::try_from(id.0)
            .ok()
            .and_then(|index| self.clip_chains.get(index))
            .filter(|_| id.1 == self.page)
            .copied()
            .ok_or(UNKNOWN_CLIP)
    }

    /// Items say in this way that nothing clips them. Stacking contexts can't.
    fn item_clip(&self, id: ClipChainId) -> Result<(), Refused> {
        if id != ClipChainId::INVALID {
            self.clip_chain(id)?;
        }
        Ok(())
    }

    fn define_clip(&mut self, id: ClipId, space: SpatialId) -> Result<(), Refused> {
        self.space(space)?;
        ensure(id == ClipId(self.clips, self.page), UNKNOWN_CLIP)?;
        self.clips += 1;
        Ok(())
    }

    fn common(&self, common: &CommonItemProperties) -> Result<(), Refused> {
        self.space(common.spatial_id)?;
        self.item_clip(common.clip_chain_id)?;
        check_flags(common.flags)?;
        ensure(finite_rect(&common.clip_rect), NOT_A_NUMBER)
    }

    fn items(&mut self, list: &BuiltDisplayList) -> Result<(), Refused> {
        let mut in_shadow = false;
        let mut in_reference_frame = false;
        // How many filters the next item has.
        let mut filters = 0;

        let mut items = list.iter();
        while let Some(item) = items.next_raw() {
            if in_reference_frame && *item.item() != DisplayItem::PopReferenceFrame {
                return Err(UNBALANCED);
            }
            if in_shadow
                && !matches!(
                    item.item(),
                    DisplayItem::Text(_)
                        | DisplayItem::Line(_)
                        | DisplayItem::Rectangle(_)
                        | DisplayItem::PushShadow(_)
                        | DisplayItem::PopAllShadows
                )
            {
                return Err(UNBALANCED);
            }

            let is_finite = match item.item() {
                DisplayItem::Rectangle(rectangle) => {
                    self.common(&rectangle.common)?;
                    if let PropertyBinding::Binding(key, _) = rectangle.color {
                        ensure(key == caret_key(self.page)?, NOT_FROM_LAYOUT)?;
                    }
                    finite_rect(&rectangle.bounds)
                }
                DisplayItem::HitTest(area) => {
                    self.space(area.spatial_id)?;
                    self.item_clip(area.clip_chain_id)?;
                    check_flags(area.flags)?;
                    finite_rect(&area.rect)
                }
                DisplayItem::Text(text) => {
                    self.common(&text.common)?;
                    let glyphs = item.glyphs();
                    check_count(glyphs.iter().len(), 12, glyphs.bytes())?;
                    self.drawing.fonts.insert(text.font_key);
                    finite_rect(&text.bounds)
                }
                DisplayItem::Line(line) => {
                    self.common(&line.common)?;
                    finite_rect(&line.area) && line.wavy_line_thickness.is_finite()
                }
                DisplayItem::Border(border) => {
                    self.common(&border.common)?;
                    let widths = border.widths;
                    finite_rect(&border.bounds)
                        && finite(&[widths.top, widths.right, widths.bottom, widths.left])
                        && match &border.details {
                            BorderDetails::Normal(normal) => {
                                ensure(normal.do_aa, NOT_FROM_LAYOUT)?;
                                finite_radius(&normal.radius)
                            }
                            BorderDetails::NinePatch(border) => {
                                self.border_image(border)?;
                                true
                            }
                        }
                }
                DisplayItem::BoxShadow(shadow) => {
                    self.common(&shadow.common)?;
                    finite_rect(&shadow.box_bounds)
                        && finite_vector(shadow.offset)
                        && finite(&[shadow.blur_radius, shadow.spread_radius])
                        && finite_radius(&shadow.border_radius)
                        && finite_radius(&shadow.shadow_radius)
                }
                DisplayItem::PushShadow(shadow) => {
                    in_shadow = true;
                    self.space(shadow.space_and_clip.spatial_id)?;
                    self.item_clip(shadow.space_and_clip.clip_chain_id)?;
                    finite_shadow(&shadow.shadow)
                }
                DisplayItem::PopAllShadows => {
                    ensure(in_shadow, UNBALANCED)?;
                    in_shadow = false;
                    true
                }
                DisplayItem::Gradient(gradient) => {
                    self.common(&gradient.common)?;
                    finite_rect(&gradient.bounds)
                        && finite_size(gradient.tile_size)
                        && finite_size(gradient.tile_spacing)
                }
                DisplayItem::RadialGradient(gradient) => {
                    self.common(&gradient.common)?;
                    finite_rect(&gradient.bounds)
                        && finite_size(gradient.tile_size)
                        && finite_size(gradient.tile_spacing)
                }
                DisplayItem::ConicGradient(gradient) => {
                    self.common(&gradient.common)?;
                    finite_rect(&gradient.bounds)
                        && finite_size(gradient.tile_size)
                        && finite_size(gradient.tile_spacing)
                }
                DisplayItem::Image(image) => {
                    self.common(&image.common)?;
                    self.drawing.images.insert(image.image_key);
                    finite_rect(&image.bounds)
                }
                DisplayItem::RepeatingImage(image) => {
                    self.common(&image.common)?;
                    self.drawing.images.insert(image.image_key);
                    finite_rect(&image.bounds)
                        && finite_size(image.stretch_size)
                        && finite_size(image.tile_spacing)
                }
                DisplayItem::BackdropFilter(filter) => {
                    self.common(&filter.common)?;
                    self.reach(Depth {
                        effects: self.effects + 1 + filters,
                        spaces: 0,
                    })?;
                    true
                }

                DisplayItem::RectClip(clip) => {
                    self.define_clip(clip.id, clip.spatial_id)?;
                    finite_rect(&clip.clip_rect)
                }
                DisplayItem::RoundedRectClip(clip) => {
                    self.define_clip(clip.id, clip.spatial_id)?;
                    finite_rect(&clip.clip.rect) && finite_radius(&clip.clip.radii)
                }
                DisplayItem::ClipChain(chain) => {
                    ensure(
                        chain.id == ClipChainId(self.clip_chains.len() as u64, self.page),
                        UNKNOWN_CLIP,
                    )?;
                    let clips = item.clip_chain_items();
                    check_count(clips.iter().len(), 16, clips.bytes())?;
                    for clip in clips {
                        let is_known = (1..self.clips).contains(&clip.0) && clip.1 == self.page;
                        ensure(is_known, UNKNOWN_CLIP)?;
                    }
                    let depth = match chain.parent {
                        Some(parent) => self.clip_chain(parent)? + 1,
                        None => 1,
                    };
                    ensure(depth <= MOST_CLIPS, TOO_DEEP)?;
                    self.clip_chains.push(depth);
                    true
                }

                DisplayItem::Iframe(frame) => {
                    self.item_clip(frame.space_and_clip.clip_chain_id)?;
                    let spaces = self.space(frame.space_and_clip.spatial_id)?;
                    ensure(frame.ignore_missing_pipeline, NOT_FROM_LAYOUT)?;
                    let depth = Depth {
                        effects: self.effects + 1,
                        spaces,
                    };
                    self.drawing.frames.push((frame.pipeline_id, depth));
                    finite_rect(&frame.bounds) && finite_rect(&frame.clip_rect)
                }
                // Pages define all their spaces first, and put nothing between these.
                DisplayItem::PushReferenceFrame(_) => {
                    in_reference_frame = true;
                    true
                }
                DisplayItem::PopReferenceFrame => {
                    ensure(in_reference_frame, UNBALANCED)?;
                    in_reference_frame = false;
                    true
                }
                DisplayItem::PushStackingContext(context) => {
                    self.space(context.spatial_id)?;
                    check_flags(context.prim_flags)?;
                    if let Some(clip) = context.stacking_context.clip_chain_id {
                        self.clip_chain(clip)?;
                    }
                    ensure(
                        context.snapshot.is_none()
                            && context.stacking_context.raster_space == RasterSpace::Screen
                            && StackingContextFlags::IS_BLEND_CONTAINER
                                .contains(context.stacking_context.flags),
                        NOT_FROM_LAYOUT,
                    )?;
                    let levels = filters.max(1);
                    self.contexts.push(levels);
                    self.effects += levels;
                    self.reach(Depth {
                        effects: self.effects,
                        spaces: 0,
                    })?;
                    true
                }
                DisplayItem::PopStackingContext => {
                    self.effects -= self.contexts.pop().ok_or(UNBALANCED)?;
                    true
                }

                // These belong to the next item.
                DisplayItem::SetGradientStops => {
                    let stops = item.gradient_stops();
                    check_count(stops.iter().len(), 20, stops.bytes())?;
                    ensure(
                        stops.iter().all(|stop| stop.offset.is_finite()),
                        NOT_A_NUMBER,
                    )?;
                    ensure(stops.iter().len() <= MOST_COLORS, TOO_MANY_COLORS)?;
                    continue;
                }
                DisplayItem::SetFilterOps => {
                    filters = 0;
                    for filter in item.filters() {
                        if let FilterOp::Opacity(PropertyBinding::Binding(key, now), value) = filter
                        {
                            let moving = &mut self.drawing.moving;
                            let expected = moving_key(self.page, moving.opacities);
                            ensure(expected == Some(key), NOT_FROM_LAYOUT)?;
                            ensure(is_opacity(now) && is_opacity(value), NOT_A_NUMBER)?;
                            ensure(moving.opacities < MOST_MOVING, TOO_MANY_MOVING)?;
                            moving.opacities += 1;
                        } else {
                            check_filter(&filter)?;
                        }
                        filters += 1;
                    }
                    continue;
                }

                DisplayItem::YuvImage(_)
                | DisplayItem::ImageMaskClip(_)
                | DisplayItem::SetFilterData
                | DisplayItem::SetPoints
                | DisplayItem::DebugMarker(_) => return Err(NOT_FROM_LAYOUT),
            };
            ensure(is_finite, NOT_A_NUMBER)?;
            filters = 0;
        }
        ensure(
            self.contexts.is_empty() && !in_shadow && !in_reference_frame,
            UNBALANCED,
        )
    }

    fn border_image(&mut self, border: &NinePatchBorder) -> Result<(), Refused> {
        if let NinePatchBorderSource::Image(key, _) = border.source {
            self.drawing.images.insert(key);
        }
        let slice = border.slice;
        ensure(
            [slice.top, slice.right, slice.bottom, slice.left]
                .into_iter()
                .chain([border.width, border.height])
                .all(|side| (0..=MOST_PIXELS).contains(&side)),
            "a border image has a size that can't exist",
        )
    }
}

fn check_flags(flags: PrimitiveFlags) -> Result<(), Refused> {
    ensure(
        PrimitiveFlags::IS_BACKFACE_VISIBLE.contains(flags),
        NOT_FROM_LAYOUT,
    )
}

/// The browser makes room for as many values as a list says it has, so they must be there. After
/// the count and the values there's always room for one more.
fn check_count(count: usize, size: usize, bytes: &[u8]) -> Result<(), Refused> {
    let needed = count.checked_mul(size).and_then(|all| all.checked_add(8));
    ensure(needed.is_some_and(|needed| needed < bytes.len()), CUT_OFF)
}

fn check_filter(filter: &FilterOp) -> Result<(), Refused> {
    let is_finite = match filter {
        FilterOp::Blur(x, y) => finite(&[*x, *y]) && *x >= 0.0 && *y >= 0.0,
        FilterOp::Brightness(value)
        | FilterOp::Contrast(value)
        | FilterOp::Grayscale(value)
        | FilterOp::HueRotate(value)
        | FilterOp::Invert(value)
        | FilterOp::Saturate(value)
        | FilterOp::Sepia(value) => value.is_finite(),
        FilterOp::Opacity(PropertyBinding::Value(binding), value) => finite(&[*binding, *value]),
        FilterOp::DropShadow(shadow) => finite_shadow(shadow),
        _ => return Err(NOT_FROM_LAYOUT),
    };
    ensure(is_finite, NOT_A_NUMBER)
}

fn ensure(allowed: bool, reason: Refused) -> Result<(), Refused> {
    allowed.then_some(()).ok_or(reason)
}

fn finite(values: &[f32]) -> bool {
    values.iter().all(|value| value.is_finite())
}

fn is_opacity(value: f32) -> bool {
    (0.0..=1.0).contains(&value)
}

fn finite_point<U>(point: Point2D<f32, U>) -> bool {
    finite(&point.to_array())
}

pub(crate) fn finite_vector<U>(vector: Vector2D<f32, U>) -> bool {
    finite(&vector.to_array())
}

fn finite_size<U>(size: Size2D<f32, U>) -> bool {
    finite(&size.to_array())
}

fn finite_rect<U>(rect: &Box2D<f32, U>) -> bool {
    finite_point(rect.min) && finite_point(rect.max)
}

fn finite_margins<U>(margins: &SideOffsets2D<Option<f32>, U>) -> bool {
    [margins.top, margins.right, margins.bottom, margins.left]
        .into_iter()
        .flatten()
        .all(f32::is_finite)
}

fn finite_radius(radius: &BorderRadius) -> bool {
    [
        radius.top_left,
        radius.top_right,
        radius.bottom_left,
        radius.bottom_right,
    ]
    .into_iter()
    .all(finite_size)
}

fn finite_shadow(shadow: &Shadow) -> bool {
    finite_vector(shadow.offset) && shadow.blur_radius.is_finite()
}

#[cfg(test)]
pub(crate) mod tests {
    use embedder_traits::ViewportDetails;
    use euclid::{Scale, Size2D};
    use paint_api::display_list::{
        AxesScrollSensitivity, ReferenceFrameNodeInfo, ScrollType, ScrollableNodeInfo, TouchAction,
    };
    use servo_base::Epoch;
    use servo_base::id::ScrollTreeNodeId;
    use webrender_api::units::{
        LayoutPoint, LayoutRect, LayoutSize, LayoutTransform, LayoutVector2D,
    };
    use webrender_api::{
        AlphaType, ColorF, DisplayListBuilder, DisplayListPayload, ExtendMode, FilterData,
        GlyphInstance, GradientStop, HasScrollLinkedEffect, IdNamespace, ImageRendering,
        MixBlendMode, SnapshotInfo, SpaceAndClipInfo, TransformStyle,
    };

    use super::*;

    const PAGE: PipelineId = PipelineId(1, 1);
    const OTHER: PipelineId = PipelineId(2, 1);

    pub(crate) fn rect() -> LayoutRect {
        LayoutRect::from_origin_and_size(LayoutPoint::zero(), LayoutSize::new(100.0, 100.0))
    }

    pub(crate) fn info(page: PipelineId) -> PaintDisplayListInfo {
        let details = ViewportDetails {
            size: Size2D::new(800.0, 600.0),
            hidpi_scale_factor: Scale::new(1.0),
            device_size: Size2D::new(800.0, 600.0),
        };
        let sensitivity = AxesScrollSensitivity {
            x: ScrollType::Script,
            y: ScrollType::Script,
        };
        let mut info =
            PaintDisplayListInfo::new(details, rect(), page, Epoch(1), sensitivity, false);
        number_nodes(&mut info);
        info
    }

    fn number_nodes(info: &mut PaintDisplayListInfo) {
        let ids = 0..info.scroll_tree.nodes.len();
        let ids = ids.map(|index| SpatialId::new(index, info.pipeline_id));
        info.scroll_tree.update_mapping(ids.collect());
    }

    /// The space and the clip of an item without anything special.
    pub(crate) fn plain(page: PipelineId) -> SpaceAndClipInfo {
        SpaceAndClipInfo {
            spatial_id: SpatialId::root_scroll_node(page),
            clip_chain_id: ClipChainId::INVALID,
        }
    }

    pub(crate) fn common(page: PipelineId) -> CommonItemProperties {
        CommonItemProperties::new(rect(), plain(page))
    }

    pub(crate) fn build(
        page: PipelineId,
        draw: impl FnOnce(&mut DisplayListBuilder),
    ) -> BuiltDisplayList {
        let mut builder = DisplayListBuilder::new(page);
        builder.begin();
        draw(&mut builder);
        builder.end().1
    }

    fn check_drawn(draw: impl FnOnce(&mut DisplayListBuilder)) -> Result<Drawing, Refused> {
        check(&info(PAGE), &build(PAGE, draw))
    }

    pub(crate) fn push_effect(builder: &mut DisplayListBuilder, page: PipelineId) {
        push_context(builder, page, None, &[]);
    }

    fn push_context(
        builder: &mut DisplayListBuilder,
        page: PipelineId,
        clip: Option<ClipChainId>,
        filters: &[FilterOp],
    ) {
        builder.push_stacking_context(
            SpatialId::root_scroll_node(page),
            PrimitiveFlags::default(),
            clip,
            TransformStyle::Flat,
            MixBlendMode::Normal,
            filters,
            &[],
            RasterSpace::Screen,
            StackingContextFlags::empty(),
            None,
        );
    }

    fn push_text(builder: &mut DisplayListBuilder, font: FontInstanceKey) {
        let glyph = GlyphInstance {
            index: 3,
            point: LayoutPoint::zero(),
        };
        builder.push_text(
            &common(PAGE),
            rect(),
            &[glyph, glyph],
            font,
            ColorF::BLACK,
            None,
        );
    }

    /// Adds a node both to the scroll tree and to the display list, as pages do.
    fn add_scroll_frame(
        info: &mut PaintDisplayListInfo,
        builder: &mut DisplayListBuilder,
        parent: usize,
        owner: PipelineId,
    ) {
        let page = info.pipeline_id;
        let external_id = ExternalScrollId(7, owner);
        info.scroll_tree.add_scroll_tree_node(
            Some(ScrollTreeNodeId { index: parent }),
            SpatialTreeNodeInfo::Scroll(ScrollableNodeInfo {
                external_id,
                content_rect: rect(),
                clip_rect: rect(),
                scroll_sensitivity: AxesScrollSensitivity {
                    x: ScrollType::Script,
                    y: ScrollType::Script,
                },
                touch_action: TouchAction::Auto,
                offset: LayoutVector2D::zero(),
                offset_changed: Default::default(),
            }),
        );
        number_nodes(info);
        builder.define_scroll_frame(
            SpatialId::new(parent, page),
            external_id,
            rect(),
            rect(),
            LayoutVector2D::zero(),
            0,
            HasScrollLinkedEffect::No,
        );
    }

    #[test]
    fn a_normal_page_is_drawn() {
        let font = FontInstanceKey::new(IdNamespace(5), 6);
        let image = ImageKey::new(IdNamespace(5), 7);
        let mut info = info(PAGE);
        let list = build(PAGE, |builder| {
            add_scroll_frame(&mut info, builder, 1, PAGE);
            add_scroll_frame(&mut info, builder, 2, PAGE);
            let clip = builder.define_clip_rect(SpatialId::new(2, PAGE), rect());
            let outer = builder.define_clip_chain(None, [clip]);
            let clip = builder.define_clip_rect(SpatialId::new(3, PAGE), rect());
            let inner = builder.define_clip_chain(Some(outer), [clip]);
            let filters = [FilterOp::Blur(1.0, 1.0), FilterOp::Sepia(0.5)];
            push_context(builder, PAGE, Some(inner), &filters);
            builder.push_rect(&common(PAGE), rect(), ColorF::WHITE);
            let shadow = Shadow {
                offset: LayoutVector2D::new(1.0, 1.0),
                color: ColorF::BLACK,
                blur_radius: 2.0,
            };
            builder.push_shadow(&plain(PAGE), shadow, true);
            push_text(builder, font);
            builder.pop_all_shadows();
            builder.push_image(
                &common(PAGE),
                rect(),
                ImageRendering::Auto,
                AlphaType::PremultipliedAlpha,
                image,
                ColorF::WHITE,
            );
            builder.push_iframe(rect(), rect(), &plain(PAGE), OTHER, true);
            builder.pop_stacking_context();
        });
        let drawing = check(&info, &list).unwrap();
        assert_eq!(drawing.fonts, HashSet::from([font]));
        assert_eq!(drawing.images, HashSet::from([image]));
        let frame = Depth {
            effects: 3,
            spaces: 2,
        };
        assert_eq!(drawing.frames, [(OTHER, frame)]);
        let depth = Depth {
            effects: 2,
            spaces: 4,
        };
        assert_eq!(drawing.depth, depth);
        // This is what a page starts with.
        assert!(check(&super::tests::info(PAGE), &BuiltDisplayList::default()).is_ok());
    }

    #[test]
    fn names_have_to_be_defined() {
        for space in [
            SpatialId::new(2, PAGE),
            SpatialId::new(usize::MAX, PAGE),
            SpatialId::root_scroll_node(OTHER),
        ] {
            let result = check_drawn(|builder| {
                let mut common = common(PAGE);
                common.spatial_id = space;
                builder.push_rect(&common, rect(), ColorF::WHITE);
            });
            assert_eq!(result.unwrap_err(), UNKNOWN_SPACE);
        }
        let unknown = [
            ClipChainId(0, PAGE),
            ClipChainId(u64::MAX, PAGE),
            ClipChainId(0, OTHER),
        ];
        for clip in unknown {
            let result = check_drawn(|builder| {
                let mut common = common(PAGE);
                common.clip_chain_id = clip;
                builder.push_rect(&common, rect(), ColorF::WHITE);
            });
            assert_eq!(result.unwrap_err(), UNKNOWN_CLIP);
        }
        for clip in unknown.into_iter().chain([ClipChainId::INVALID]) {
            let result = check_drawn(|builder| {
                push_context(builder, PAGE, Some(clip), &[]);
                builder.pop_stacking_context();
            });
            assert_eq!(result.unwrap_err(), UNKNOWN_CLIP);
            let result = check_drawn(|builder| {
                let own = builder.define_clip_rect(SpatialId::root_scroll_node(PAGE), rect());
                builder.define_clip_chain(Some(clip), [own]);
            });
            assert_eq!(result.unwrap_err(), UNKNOWN_CLIP);
        }
        for clip in [ClipId(1, PAGE), ClipId(0, PAGE), ClipId(1, OTHER)] {
            let result = check_drawn(|builder| {
                builder.define_clip_chain(None, [clip]);
            });
            assert_eq!(result.unwrap_err(), UNKNOWN_CLIP);
        }
        // Another page's ids.
        let list = build(OTHER, |builder| {
            builder.define_clip_rect(SpatialId::root_scroll_node(PAGE), rect());
        });
        assert_eq!(check(&info(PAGE), &list).unwrap_err(), UNKNOWN_CLIP);
    }

    #[test]
    fn everything_is_closed_in_order() {
        assert_eq!(
            check_drawn(|builder| builder.pop_stacking_context()).unwrap_err(),
            UNBALANCED
        );
        assert_eq!(
            check_drawn(|builder| push_context(builder, PAGE, None, &[])).unwrap_err(),
            UNBALANCED
        );
        assert_eq!(
            check_drawn(|builder| builder.pop_all_shadows()).unwrap_err(),
            UNBALANCED
        );
        assert_eq!(
            check_drawn(|builder| builder.pop_reference_frame()).unwrap_err(),
            UNBALANCED
        );
        let shadow = Shadow {
            offset: LayoutVector2D::zero(),
            color: ColorF::BLACK,
            blur_radius: 2.0,
        };
        let result = check_drawn(|builder| {
            push_context(builder, PAGE, None, &[]);
            builder.push_shadow(&plain(PAGE), shadow, true);
            builder.pop_stacking_context();
        });
        assert_eq!(result.unwrap_err(), UNBALANCED);
        let result = check_drawn(|builder| builder.push_shadow(&plain(PAGE), shadow, true));
        assert_eq!(result.unwrap_err(), UNBALANCED);
    }

    #[test]
    fn nesting_has_a_limit() {
        let nested = |count: usize, filters: &[FilterOp]| {
            check_drawn(|builder| {
                for _ in 0..count {
                    push_context(builder, PAGE, None, filters);
                }
                for _ in 0..count {
                    builder.pop_stacking_context();
                }
            })
        };
        assert!(nested(MOST_EFFECTS, &[]).is_ok());
        assert_eq!(nested(MOST_EFFECTS + 1, &[]).unwrap_err(), TOO_DEEP);
        let filters = [FilterOp::Sepia(0.5), FilterOp::Invert(0.5)];
        assert!(nested(MOST_EFFECTS / 2, &filters).is_ok());
        assert_eq!(
            nested(MOST_EFFECTS / 2 + 1, &filters).unwrap_err(),
            TOO_DEEP
        );

        let result = check_drawn(|builder| {
            let mut outer = None;
            for _ in 0..=MOST_CLIPS {
                let clip = builder.define_clip_rect(SpatialId::root_scroll_node(PAGE), rect());
                outer = Some(builder.define_clip_chain(outer, [clip]));
            }
        });
        assert_eq!(result.unwrap_err(), TOO_DEEP);

        let mut info = info(PAGE);
        let list = build(PAGE, |builder| {
            for parent in 1..MOST_SPACES {
                add_scroll_frame(&mut info, builder, parent, PAGE);
            }
        });
        assert_eq!(check(&info, &list).unwrap_err(), TOO_DEEP);
    }

    #[test]
    fn positions_are_numbers() {
        let mut bad = rect();
        bad.max.x = f32::NAN;
        let result = check_drawn(|builder| builder.push_rect(&common(PAGE), bad, ColorF::WHITE));
        assert_eq!(result.unwrap_err(), NOT_A_NUMBER);
        let filters = [FilterOp::Blur(f32::INFINITY, 1.0)];
        let result = check_drawn(|builder| push_context(builder, PAGE, None, &filters));
        assert_eq!(result.unwrap_err(), NOT_A_NUMBER);
        for scale in [0.0, -1.0, f32::NAN, f32::INFINITY, 1e30] {
            let mut info = info(PAGE);
            info.viewport_details.hidpi_scale_factor = Scale::new(scale);
            assert!(check(&info, &build(PAGE, |_| {})).is_err());
        }
    }

    #[test]
    fn only_what_pages_use_is_allowed() {
        let result = check_drawn(|builder| builder.push_debug(1));
        assert_eq!(result.unwrap_err(), NOT_FROM_LAYOUT);
        let result = check_drawn(|builder| {
            let data = FilterData {
                func_r_type: Default::default(),
                r_values: vec![1.0],
                func_g_type: Default::default(),
                g_values: vec![],
                func_b_type: Default::default(),
                b_values: vec![],
                func_a_type: Default::default(),
                a_values: vec![],
            };
            builder.push_filters(&[FilterOp::ComponentTransfer], &[data]);
        });
        assert_eq!(result.unwrap_err(), NOT_FROM_LAYOUT);
        let result = check_drawn(|builder| {
            builder.push_stacking_context(
                SpatialId::root_scroll_node(PAGE),
                PrimitiveFlags::default(),
                None,
                TransformStyle::Flat,
                MixBlendMode::Normal,
                &[],
                &[],
                RasterSpace::Screen,
                StackingContextFlags::empty(),
                Some(SnapshotInfo::default()),
            );
            builder.pop_stacking_context();
        });
        assert_eq!(result.unwrap_err(), NOT_FROM_LAYOUT);
        let result = check_drawn(|builder| {
            builder.push_iframe(rect(), rect(), &plain(PAGE), OTHER, false);
        });
        assert_eq!(result.unwrap_err(), NOT_FROM_LAYOUT);
        // The color of another page's caret.
        let result = check_drawn(|builder| {
            let key = caret_key(OTHER).unwrap();
            let color = PropertyBinding::Binding(key, ColorF::BLACK);
            builder.push_rect_with_animation(&common(PAGE), rect(), color);
        });
        assert_eq!(result.unwrap_err(), NOT_FROM_LAYOUT);
        let mut info = info(PAGE);
        info.caret_property_binding = Some((caret_key(OTHER).unwrap(), ColorF::BLACK));
        let list = build(PAGE, |_| {});
        assert_eq!(check(&info, &list).unwrap_err(), NOT_FROM_LAYOUT);
    }

    /// A display list with one transform and one opacity that may change, with these keys.
    pub(crate) fn with_moving(
        page: PipelineId,
        keys: [usize; 2],
    ) -> (PaintDisplayListInfo, BuiltDisplayList) {
        let mut info = info(page);
        info.scroll_tree
            .add_scroll_tree_node(Some(info.root_scroll_node_id), moving_frame());
        number_nodes(&mut info);
        let list = build(page, |builder| {
            push_moving_frame(builder, page, moving_key(page, keys[0]).unwrap());
            push_moving_opacity(builder, page, keys[1]);
        });
        (info, list)
    }

    fn moving_frame() -> SpatialTreeNodeInfo {
        SpatialTreeNodeInfo::ReferenceFrame(ReferenceFrameNodeInfo {
            origin: LayoutPoint::zero(),
            frame_origin_for_query: LayoutPoint::zero(),
            transform_style: TransformStyle::Flat,
            transform: LayoutTransform::identity().into(),
            kind: ReferenceFrameKind::default(),
            is_moving: true,
        })
    }

    fn push_moving_frame(
        builder: &mut DisplayListBuilder,
        page: PipelineId,
        key: PropertyBindingKey<LayoutTransform>,
    ) {
        builder.push_reference_frame(
            LayoutPoint::zero(),
            SpatialId::root_scroll_node(page),
            TransformStyle::Flat,
            PropertyBinding::Binding(key, LayoutTransform::identity()),
            ReferenceFrameKind::default(),
        );
        builder.pop_reference_frame();
    }

    fn push_moving_opacity(builder: &mut DisplayListBuilder, page: PipelineId, index: usize) {
        let key = moving_key(page, index).unwrap();
        let opacity = FilterOp::Opacity(PropertyBinding::Binding(key, 0.5), 0.5);
        push_context(builder, page, None, &[opacity]);
        builder.pop_stacking_context();
    }

    #[test]
    fn what_moves_has_its_own_key() {
        let (mut info, list) = with_moving(PAGE, [2, 0]);
        let moving = check(&info, &list).unwrap().moving;
        assert_eq!((&*moving.transforms, moving.opacities), (&[2][..], 1));
        for keys in [[1, 0], [3, 0], [2, 1]] {
            let (info, list) = with_moving(PAGE, keys);
            assert_eq!(check(&info, &list).unwrap_err(), NOT_FROM_LAYOUT);
        }
        let SpatialTreeNodeInfo::ReferenceFrame(frame) = &mut info.scroll_tree.nodes[2].info else {
            unreachable!();
        };
        frame.is_moving = false;
        assert_eq!(check(&info, &list).unwrap_err(), BAD_SCROLL_TREE);
        assert!(moving_key::<f32>(PipelineId(1 << 20, 1), 0).is_none());
    }

    #[test]
    fn only_so_much_may_move() {
        let frames = |count| {
            let mut info = info(PAGE);
            for _ in 0..count {
                info.scroll_tree
                    .add_scroll_tree_node(Some(info.root_scroll_node_id), moving_frame());
            }
            number_nodes(&mut info);
            let list = build(PAGE, |builder| {
                for index in 0..count {
                    let key = moving_key(PAGE, index + 2).unwrap();
                    push_moving_frame(builder, PAGE, key);
                }
            });
            check(&info, &list).map(|drawing| drawing.moving.transforms.len())
        };
        assert_eq!(frames(MOST_MOVING), Ok(MOST_MOVING));
        assert_eq!(frames(MOST_MOVING + 1), Err(TOO_MANY_MOVING));

        let opacities = |count| {
            let list = build(PAGE, |builder| {
                for index in 0..count {
                    push_moving_opacity(builder, PAGE, index);
                }
            });
            check(&info(PAGE), &list).map(|drawing| drawing.moving.opacities)
        };
        assert_eq!(opacities(MOST_MOVING), Ok(MOST_MOVING));
        assert_eq!(opacities(MOST_MOVING + 1), Err(TOO_MANY_MOVING));
    }

    #[test]
    fn a_gradient_has_a_limit() {
        let stop = GradientStop {
            offset: 0.0,
            color: ColorF::BLACK,
        };
        let with = |count| check_drawn(|builder| builder.push_stops(&vec![stop; count]));
        assert!(with(MOST_COLORS).is_ok());
        assert_eq!(with(MOST_COLORS + 1).unwrap_err(), TOO_MANY_COLORS);
    }

    #[test]
    fn a_list_is_whole() {
        let list = build(PAGE, |builder| {
            push_text(builder, FontInstanceKey::new(IdNamespace(5), 6));
            let stop = GradientStop {
                offset: 0.0,
                color: ColorF::BLACK,
            };
            builder.push_stops(&[stop, stop]);
            let gradient = builder.create_gradient(
                rect().min,
                rect().max,
                vec![stop, stop],
                ExtendMode::Clamp,
            );
            let size = rect().size();
            builder.push_gradient(&common(PAGE), rect(), gradient, size, size);
            push_context(builder, PAGE, None, &[FilterOp::Sepia(0.5)]);
            builder.pop_stacking_context();
        });
        let (payload, descriptor) = list.into_data();
        let check_items = |items_data: Vec<u8>| {
            let payload = DisplayListPayload {
                items_data,
                spatial_tree: payload.spatial_tree.clone(),
            };
            check(
                &info(PAGE),
                &BuiltDisplayList::from_data(payload, descriptor),
            )
        };
        assert!(check_items(payload.items_data.clone()).is_ok());

        // None of these may panic or ask for a lot of memory. Some of them are harmless.
        for position in 0..payload.items_data.len() {
            let _ = check_items(payload.items_data[..position].to_vec());
            for value in [0, 1, 0x7f, 0xff] {
                let mut items = payload.items_data.clone();
                items[position] = value;
                let _ = check_items(items);
            }
        }
        assert_eq!(check_count(2, 12, &[0; 32]), Err(CUT_OFF));
        assert_eq!(check_count(2, 12, &[0; 33]), Ok(()));
        assert_eq!(check_count(usize::MAX, 12, &[0; 33]), Err(CUT_OFF));
        assert_eq!(check_count(usize::MAX / 12, 12, &[0; 33]), Err(CUT_OFF));
    }

    #[test]
    fn the_scroll_tree_is_a_tree() {
        let list = |info: &mut PaintDisplayListInfo| {
            build(PAGE, |builder| {
                add_scroll_frame(info, builder, 1, PAGE);
                add_scroll_frame(info, builder, 1, PAGE);
            })
        };
        let refused = |change: fn(&mut PaintDisplayListInfo)| {
            let mut info = info(PAGE);
            let list = list(&mut info);
            assert!(check(&info, &list).is_ok());
            change(&mut info);
            assert_eq!(check(&info, &list).unwrap_err(), BAD_SCROLL_TREE);
        };
        refused(|info| info.scroll_tree.nodes[1].parent = Some(ScrollTreeNodeId { index: 1 }));
        refused(|info| info.scroll_tree.nodes[2].parent = Some(ScrollTreeNodeId { index: 3 }));
        refused(|info| info.scroll_tree.nodes[2].parent = None);
        refused(|info| info.scroll_tree.nodes[0].parent = Some(ScrollTreeNodeId { index: 1 }));
        refused(|info| info.scroll_tree.nodes[2].parent = Some(ScrollTreeNodeId { index: 99 }));
        refused(|info| info.scroll_tree.nodes[2].webrender_id = None);
        // Another tree than in the display list.
        refused(|info| {
            let nodes = &mut info.scroll_tree.nodes;
            nodes[1].children.pop();
            nodes[2].children.push(ScrollTreeNodeId { index: 3 });
            nodes[3].parent = Some(ScrollTreeNodeId { index: 2 });
        });
        refused(|info| {
            let nodes = &mut info.scroll_tree.nodes;
            nodes[1].children.push(ScrollTreeNodeId { index: 2 });
        });
        refused(|info| {
            let nodes = &mut info.scroll_tree.nodes;
            nodes[3].children.push(ScrollTreeNodeId { index: 1 });
        });
        refused(|info| {
            let nodes = &mut info.scroll_tree.nodes;
            nodes[1].children.push(ScrollTreeNodeId { index: 99 });
        });
        refused(|info| info.root_scroll_node_id.index = 99);
        refused(|info| info.root_reference_frame_id.index = 1);
        refused(|info| info.scroll_tree.nodes.truncate(1));
        refused(|info| info.scroll_tree.nodes.truncate(3));
        refused(|info| {
            let place = (ScrollTreeNodeId { index: 99 }, rect());
            info.iframes.insert(OTHER, place);
        });

        // What the browser's own frames can do.
        for (is_2d_scale_translation, should_snap) in [(true, false), (false, true)] {
            let kind = ReferenceFrameKind::Transform {
                is_2d_scale_translation,
                should_snap,
                paired_with_perspective: false,
            };
            assert_eq!(check_kind(&kind, PAGE), Err(NOT_FROM_LAYOUT));
        }

        // A scroll position of another page.
        let mut info = info(PAGE);
        let list = build(PAGE, |builder| {
            add_scroll_frame(&mut info, builder, 1, OTHER);
        });
        assert!(check(&info, &list).is_err());
    }

    #[test]
    fn ids_that_cannot_exist_are_noticed() {
        assert_eq!(page_id(PipelineId(1, 0)), None);
        assert_eq!(page_id(PAGE).map(PipelineId::from), Some(PAGE));
    }
}
