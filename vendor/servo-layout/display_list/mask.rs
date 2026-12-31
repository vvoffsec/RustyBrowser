/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The masks of boxes that show only a background color, which is how pages draw their icons.

use std::array;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use euclid::{SideOffsets2D, Size2D};
use layout_api::LayoutImageDestination;
use log::warn;
use net_traits::image_cache::{Image as CachedImage, ImageCache, ImageOrMetadataAvailable};
use net_traits::request::{CorsSettings, InternalRequest};
use paint_api::{CrossProcessPaintApi, SerializableImageData};
use pixels::{CorsStatus, PixelFormat, RasterImage};
use servo_base::generic_channel::GenericSharedMemory;
use style::computed_values::background_clip::single_value::T as Clip;
use style::computed_values::background_origin::single_value::T as Origin;
use style::computed_values::mask_mode::single_value::T as MaskMode;
use style::values::computed::image::Image;
use webrender_api::{
    AlphaType, ColorF, ImageDescriptor, ImageDescriptorFlags, ImageFormat, ImageKey,
};

use super::background::{get_cyclic, layout_tiles};
use super::{BuilderForBoxFragment, DisplayListBuilder, ToWebRender, TraversalState, rgba};
use crate::context::LayoutImageCacheResult;
use crate::fragment_tree::{BackgroundMode, Fragment};
use crate::replaced::NaturalSizes;

/// The largest width and height of a box with a mask, and of its picture, in device pixels.
const LONGEST_SIDE: i32 = 1024;

/// How large these pictures may be together, for all pages of the process.
const MOST_BYTES: usize = 16 << 20;
static BYTES: AtomicUsize = AtomicUsize::new(0);

struct MaskTile {
    key: ImageKey,
    bytes: usize,
    /// Of the picture without the color. As long as they are here, the image cache doesn't drop
    /// it. Otherwise it would come back with another key.
    _pixels: Arc<Vec<u8>>,
    is_used: bool,
}

impl MaskTile {
    fn free(&self, paint_api: &CrossProcessPaintApi) {
        BYTES.fetch_sub(self.bytes, Ordering::Relaxed);
        paint_api.delete_image(self.key);
    }
}

/// The pictures of masks in the colors of their boxes, as the last display list shows them.
pub(crate) struct MaskTiles {
    paint_api: CrossProcessPaintApi,
    /// By the picture, the color, and whether the picture's luminance is the mask.
    tiles: HashMap<(ImageKey, [u8; 4], bool), MaskTile>,
    /// Whether there was no room for a picture since the last call of `drop_unused`.
    was_full: bool,
    /// Whether the last call of `drop_unused` asked for another display list.
    has_asked: bool,
    has_warned: bool,
}

impl MaskTiles {
    pub(crate) fn new(paint_api: CrossProcessPaintApi) -> Self {
        Self {
            paint_api,
            tiles: HashMap::new(),
            was_full: false,
            has_asked: false,
            has_warned: false,
        }
    }

    /// Frees the pictures that weren't asked for since the last call. Returns whether another
    /// display list may show masks that there was no room for before.
    pub(crate) fn drop_unused(&mut self) -> bool {
        let before = self.tiles.len();
        self.tiles.retain(|_, tile| {
            let is_used = std::mem::take(&mut tile.is_used);
            if !is_used {
                tile.free(&self.paint_api);
            }
            is_used
        });
        // shortcut: only sees room that this page made, not another page of the process. Tell the
        // other pages if sites with more than 16 MB of masks turn up.
        let has_room = std::mem::take(&mut self.was_full) && self.tiles.len() < before;
        // Never twice in a row, so that this ends for pages that need too much.
        self.has_asked = has_room && !self.has_asked;
        self.has_asked
    }

    fn warn_once(&mut self) {
        if !std::mem::replace(&mut self.has_warned, true) {
            warn!("A box is drawn without its mask, which is too large or isn't supported yet");
        }
    }

    /// Returns nothing if the picture is too large, or there's no room for it.
    fn get(
        &mut self,
        image_cache: &dyn ImageCache,
        image: &RasterImage,
        color: [u8; 4],
        luminance: bool,
    ) -> Option<ImageKey> {
        let id = (image.id?, color, luminance);
        if let Some(tile) = self.tiles.get_mut(&id) {
            tile.is_used = true;
            return Some(tile.key);
        }

        let (width, height) = (image.metadata.width as i32, image.metadata.height as i32);
        // Images aren't decoded to other formats.
        if width.max(height) > LONGEST_SIDE || image.format != PixelFormat::RGBA8 {
            return None;
        }
        let bytes = (width * height * 4) as usize;
        let fits = BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes <= MOST_BYTES;
        let key = if fits {
            image_cache.get_image_key()
        } else {
            self.was_full = true;
            None
        };
        let Some(key) = key else {
            BYTES.fetch_sub(bytes, Ordering::Relaxed);
            return None;
        };
        let flags = ImageDescriptorFlags::ALLOW_MIPMAPS;
        let descriptor = ImageDescriptor::new(width, height, ImageFormat::RGBA8, flags);
        // shortcut: only the first frame, when pages use animated masks.
        let pixels = tint(image.first_frame().bytes, color, luminance);
        let data = SerializableImageData::Raw(GenericSharedMemory::from_vec(pixels));
        self.paint_api.add_image(key, descriptor, data, false);
        let tile = MaskTile {
            key,
            bytes,
            _pixels: image.bytes.clone(),
            is_used: true,
        };
        self.tiles.insert(id, tile);
        Some(key)
    }
}

impl Drop for MaskTiles {
    fn drop(&mut self) {
        for tile in self.tiles.values() {
            tile.free(&self.paint_api);
        }
    }
}

/// Returns pixels of that color, with the mask in their alpha. The colors in `pixels` and in the
/// result are multiplied by the alpha.
fn tint(pixels: &[u8], [red, green, blue, alpha]: [u8; 4], luminance: bool) -> Vec<u8> {
    let tints: [[u8; 4]; 256] = array::from_fn(|mask| {
        [red, green, blue, 255].map(|channel| {
            let product = usize::from(channel) * usize::from(alpha) * mask;
            ((product + 255 * 255 / 2) / (255 * 255)) as u8
        })
    });
    let (pixels, _) = pixels.as_chunks::<4>();
    let tinted = pixels.iter().flat_map(|&[red, green, blue, alpha]| {
        let mask = if luminance {
            // <https://drafts.fxtf.org/css-masking-1/#MaskValues>
            let [red, green, blue] = [red, green, blue].map(f32::from);
            (0.2125 * red + 0.7154 * green + 0.0721 * blue).round() as u8
        } else {
            alpha
        };
        tints[usize::from(mask)]
    });
    tinted.collect()
}

/// Whether the fragment is a line with nothing on it.
fn is_empty(fragment: &Fragment) -> bool {
    matches!(fragment, Fragment::Positioning(line) if line.children.iter().all(is_empty))
}

impl BuilderForBoxFragment<'_> {
    fn shows_only_a_color(&self) -> bool {
        let style = self.fragment.style();
        let effects = style.get_effects();
        let mut background_images = style.get_background().background_image.0.iter();
        matches!(self.fragment.background_mode, BackgroundMode::Normal) &&
            self.fragment.children.iter().all(is_empty) &&
            self.fragment.border().to_webrender() == SideOffsets2D::zero() &&
            style.get_outline().outline_style.none_or_hidden() &&
            effects.box_shadow.0.is_empty() &&
            effects.backdrop_filter.0.is_empty() &&
            background_images.all(|image| matches!(image, Image::None))
    }

    /// Paints the background color through the mask of the box. Returns false if it has none, or
    /// one that isn't supported, so that the box is drawn without it.
    pub(super) fn build_masked_background(
        &self,
        builder: &mut DisplayListBuilder,
        state: &TraversalState,
    ) -> bool {
        let style = self.fragment.style();
        let svg = style.get_svg();
        let scale = builder.device_pixel_ratio.get();
        let longest_side = self.border_rect.width().max(self.border_rect.height()) * scale;
        let url = match &svg.mask_image.0[..] {
            images if images.iter().all(|image| matches!(image, Image::None)) => return false,
            [Image::Url(url)]
                if self.shows_only_a_color() && longest_side <= LONGEST_SIDE as f32 =>
            {
                Some(url)
            },
            _ => None,
        };
        let resolver = builder.image_resolver.clone();
        let draw_without_mask = || {
            resolver.mask_tiles.lock().warn_once();
            false
        };
        // shortcut: only one picture, on a small box with just a color. The rest needs masks in
        // WebRender, when pages look wrong without them. An address with a fragment can be that
        // of a `<mask>` element.
        let Some(url) = url.filter(|url| {
            url.url()
                .is_none_or(|url| url.scheme() == "data" || url.fragment().is_none())
        }) else {
            return draw_without_mask();
        };

        // If there's no picture, or none yet, the box stays empty.
        let (Some(url), Some(tag)) = (url.url(), self.fragment.base.tag) else {
            return true;
        };
        // A page could find out the shape of a mask, so the picture's site has to agree:
        // <https://drafts.fxtf.org/css-masking-1/#priv-sec>.
        let LayoutImageCacheResult::DataAvailable(ImageOrMetadataAvailable::ImageAvailable {
            image,
            ..
        }) = resolver.get_or_request_image_or_meta(
            tag.node,
            url.clone().into(),
            Some(CorsSettings::Anonymous),
            LayoutImageDestination::DisplayListBuilding,
            InternalRequest::No,
        )
        else {
            return true;
        };
        if image.cors_status() != CorsStatus::Safe {
            return true;
        }

        let background = style.get_background();
        let layer_index = background.background_image.0.len() - 1;
        let clips = [
            svg.mask_clip.0[0],
            *get_cyclic(&background.background_clip.0, layer_index),
        ];
        // There's no border, so the padding box is the border box.
        let (painting_area, clip) = if clips.contains(&Clip::ContentBox) {
            let clip = self.content_edge_clip(builder, state, false);
            (*self.content_rect(), clip)
        } else {
            let clip = self.border_edge_clip(builder, state, false);
            (self.border_rect, clip)
        };
        let positioning_area = match svg.mask_origin.0[0] {
            Origin::ContentBox => *self.content_rect(),
            Origin::PaddingBox | Origin::BorderBox => self.border_rect,
        };
        let mut common = builder.common_properties(state, painting_area, style);
        if let Some(clip) = clip {
            common.clip_chain_id = clip;
        }
        let size = image.metadata();
        let Some(layer) = layout_tiles(
            common,
            positioning_area,
            NaturalSizes::from_width_and_height(size.width as f32, size.height as f32),
            &svg.mask_size.0[0],
            svg.mask_repeat.0[0].clone(),
            &svg.mask_position_x.0[0],
            &svg.mask_position_y.0[0],
        ) else {
            return true;
        };

        let picture = match image {
            CachedImage::Raster(image) => Some(image),
            CachedImage::Vector(image) => {
                let (width, height) = (layer.tile_size.width, layer.tile_size.height);
                let size = Size2D::new(width * scale, height * scale).try_cast::<i32>();
                let Some(size) = size.filter(|size| size.width.max(size.height) <= LONGEST_SIDE)
                else {
                    return draw_without_mask();
                };
                resolver
                    .rasterize_vector_image(image.id, size, tag.node, image.svg_id)
                    .map(Arc::new)
            },
        };
        let Some(picture) = picture else {
            return true;
        };
        let color = rgba(style.resolve_color(&background.background_color));
        let color = [color.r, color.g, color.b, color.a].map(|part| (part * 255.0).round() as u8);
        if color[3] == 0 {
            return true;
        }
        let luminance = svg.mask_mode.0[0] == MaskMode::Luminance;
        let key = resolver
            .mask_tiles
            .lock()
            .get(&*resolver.image_cache, &picture, color, luminance);
        let Some(key) = key else {
            return draw_without_mask();
        };

        let rendering = style.get_image_rendering().to_webrender();
        // This also draws a single tile, which the bounds cut out.
        builder.wr().push_repeating_image(
            &layer.common,
            layer.bounds,
            layer.tile_size,
            layer.tile_spacing,
            rendering,
            AlphaType::PremultipliedAlpha,
            key,
            ColorF::WHITE,
        );
        builder.mark_is_paintable();
        true
    }
}
