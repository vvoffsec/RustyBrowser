//! Draws egui's triangles into ordinary memory, so that no graphics driver has to be loaded.

use std::collections::HashMap;

use egui::epaint::{ClippedPrimitive, Primitive, Vertex, WHITE_UV};
use egui::{Color32, ImageData, Rect, TextureId, TexturesDelta};

/// Positions are counted in 1/256 of a pixel.
const PARTS: i64 = 256;
/// Anything further out is off every screen. This keeps the numbers below from overflowing.
const FARTHEST: f32 = (1 << 20) as f32;

/// The pictures that triangles are filled with. For us that's only the one with all letters.
#[derive(Default)]
pub struct Textures(HashMap<TextureId, Texture>);

struct Texture {
    size: [usize; 2],
    pixels: Vec<Color32>,
}

impl Textures {
    /// Takes what has changed. egui insists that all changes are taken out of `delta`.
    pub fn apply(&mut self, delta: &mut TexturesDelta) {
        for (id, changes) in delta.set.drain() {
            for change in changes {
                let ImageData::Color(image) = &change.image;
                let [width, height] = image.resolution();
                let Some([left, top]) = change.pos else {
                    let pixels = image.pixels().to_vec();
                    let size = [width, height];
                    self.0.insert(id, Texture { size, pixels });
                    continue;
                };
                let Some(texture) = self.0.get_mut(&id) else {
                    continue;
                };
                for (row, line) in image.pixels().chunks_exact(width.max(1)).enumerate() {
                    let start = (top + row) * texture.size[0] + left;
                    if let Some(place) = texture.pixels.get_mut(start..start + width) {
                        place.copy_from_slice(line);
                    }
                }
            }
        }
        for id in delta.free.drain() {
            self.0.remove(&id);
        }
    }
}

impl Texture {
    /// Letters are always drawn pixel by pixel, so the nearest one is the right one.
    fn at(&self, u: f32, v: f32) -> Color32 {
        let [width, height] = self.size;
        let column = ((u * width as f32) as usize).min(width.saturating_sub(1));
        let row = ((v * height as f32) as usize).min(height.saturating_sub(1));
        let place = row * width + column;
        self.pixels.get(place).copied().unwrap_or_default()
    }
}

/// Where to draw: one number for each pixel, as `0x00RRGGBB`. These may be only some rows of the
/// window, so that several threads can draw one picture.
pub struct Canvas<'a> {
    pub pixels: &'a mut [u32],
    pub width: usize,
    /// The first row, and the one after the last.
    pub rows: std::ops::Range<usize>,
}

impl Canvas<'_> {
    pub fn fill(&mut self, color: Color32) {
        self.pixels.fill(pack(color));
    }

    /// Mixes `color` into everything that is there.
    pub fn cover(&mut self, color: Color32) {
        for pixel in &mut *self.pixels {
            *pixel = blend(*pixel, color);
        }
    }

    pub fn draw(&mut self, all: &[ClippedPrimitive], pixels_per_point: f32, textures: &Textures) {
        for ClippedPrimitive {
            clip_rect,
            primitive,
        } in all
        {
            let Primitive::Mesh(mesh) = primitive else {
                continue;
            };
            let clip = self.clip(*clip_rect, pixels_per_point);
            let texture = textures.0.get(&mesh.texture_id);
            for corners in mesh.triangles() {
                let corners = corners.map(|corner| mesh.vertices.get(corner as usize));
                if let [Some(a), Some(b), Some(c)] = corners {
                    self.triangle([a, b, c], pixels_per_point, clip, texture);
                }
            }
        }
    }

    fn clip(&self, rect: Rect, pixels_per_point: f32) -> Clip {
        // Numbers below zero become zero.
        let round = |points: f32, least: usize, most: usize| {
            ((points * pixels_per_point).round() as usize).clamp(least, most) as i64
        };
        let (first, end) = (self.rows.start, self.rows.end);
        Clip {
            left: round(rect.min.x, 0, self.width),
            top: round(rect.min.y, first, end),
            right: round(rect.max.x, 0, self.width),
            bottom: round(rect.max.y, first, end),
        }
    }

    /// Fills all pixels whose centers are inside. A center on an edge belongs to only one of the two
    /// triangles that share it, or see-through colors would show a line there.
    fn triangle(
        &mut self,
        corners: [&Vertex; 3],
        pixels_per_point: f32,
        clip: Clip,
        texture: Option<&Texture>,
    ) {
        let place = |vertex: &Vertex| {
            let part = |points: f32| {
                let pixels = (points * pixels_per_point).clamp(-FARTHEST, FARTHEST);
                (pixels * PARTS as f32).round() as i64
            };
            (part(vertex.pos.x), part(vertex.pos.y))
        };
        let [a, mut b, mut c] = corners;
        let (pa, mut pb, mut pc) = (place(a), place(b), place(c));
        let mut area = cross(pa, pb, pc);
        if area == 0 {
            return;
        }
        if area < 0 {
            (b, c, pb, pc, area) = (c, b, pc, pb, -area);
        }

        // The first row whose center is at or below the highest corner, and the last one above the
        // lowest.
        let first = |part: i64| (part - PARTS / 2 + PARTS - 1).div_euclid(PARTS);
        let top = first(pa.1.min(pb.1).min(pc.1)).max(clip.top);
        let bottom = (first(pa.1.max(pb.1).max(pc.1)) + 1).min(clip.bottom);
        let edges = [
            Edge::new(pb, pc, area),
            Edge::new(pc, pa, area),
            Edge::new(pa, pb, area),
        ];
        let paint = Paint::new([a, b, c], texture);
        for row in top..bottom {
            let (mut left, mut right) = (clip.left, clip.right);
            for edge in &edges {
                edge.limit(row, &mut left, &mut right);
            }
            if left >= right {
                continue;
            }
            // Both are inside the clip, and that is inside the canvas.
            let start = (row as usize - self.rows.start) * self.width;
            let range = start + left as usize..start + right as usize;
            let Some(pixels) = self.pixels.get_mut(range) else {
                continue;
            };
            paint.fill(pixels, &edges, left, row);
        }
    }
}

#[derive(Clone, Copy)]
struct Clip {
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
}

/// Twice the area of a triangle. Above zero if its corners go around clockwise on the screen.
fn cross(a: (i64, i64), b: (i64, i64), c: (i64, i64)) -> i64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

/// One side of a triangle. Its value is zero on the side, and `area` at the opposite corner.
struct Edge {
    /// The value at the center of the first pixel, and how it changes with each column and row.
    start: i64,
    column: i64,
    row: i64,
    /// 0 if centers right on this side belong to the triangle, and otherwise 1.
    least: i64,
    area: f32,
}

impl Edge {
    fn new(from: (i64, i64), to: (i64, i64), area: i64) -> Self {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let is_top_or_left = dy < 0 || (dy == 0 && dx > 0);
        Self {
            start: cross(from, to, (PARTS / 2, PARTS / 2)),
            column: -dy * PARTS,
            row: dx * PARTS,
            least: i64::from(!is_top_or_left),
            area: area as f32,
        }
    }

    /// Moves `left` and `right` in, to the columns that are on the inner side.
    fn limit(&self, row: i64, left: &mut i64, right: &mut i64) {
        // Inside is where `value + column * x >= 0`.
        let value = self.start + self.row * row - self.least;
        match self.column {
            0 if value < 0 => *right = *left,
            0 => {}
            step if step > 0 => *left = (*left).max(-value.div_euclid(step)),
            step => *right = (*right).min(value.div_euclid(-step) + 1),
        }
    }

    /// How close a pixel is to the opposite corner, from 0 to 1.
    fn weight(&self, column: i64, row: i64) -> f32 {
        (self.start + self.column * column + self.row * row) as f32 / self.area
    }
}

/// What a triangle is filled with.
enum Paint<'a> {
    Plain(Color32),
    /// Red, green, blue and opacity of each corner.
    Shaded([[f32; 4]; 3]),
    Letters {
        color: Color32,
        corners: [[f32; 2]; 3],
        texture: &'a Texture,
    },
}

impl<'a> Paint<'a> {
    fn new(corners: [&Vertex; 3], texture: Option<&'a Texture>) -> Self {
        let color = corners[0].color;
        if let Some(texture) = texture
            && corners.iter().any(|corner| corner.uv != WHITE_UV)
        {
            return Self::Letters {
                color,
                corners: corners.map(|corner| [corner.uv.x, corner.uv.y]),
                texture,
            };
        }
        if corners.iter().all(|corner| corner.color == color) {
            return Self::Plain(color);
        }
        Self::Shaded(corners.map(|corner| corner.color.to_array().map(f32::from)))
    }

    /// Fills a part of a row that starts at `left`.
    fn fill(&self, pixels: &mut [u32], edges: &[Edge; 3], left: i64, row: i64) {
        // From the first and the last pixel, so that small mistakes don't add up on the way.
        let last = left + pixels.len() as i64 - 1;
        let steps = (last - left).max(1) as f32;
        match self {
            Self::Plain(color) if color.a() == 255 => pixels.fill(pack(*color)),
            Self::Plain(color) => {
                for pixel in pixels {
                    *pixel = blend(*pixel, *color);
                }
            }
            Self::Shaded(corners) => {
                let first = mix(corners, edges, left, row);
                let end = mix(corners, edges, last, row);
                for (place, pixel) in pixels.iter_mut().enumerate() {
                    let part = place as f32 / steps;
                    let [r, g, b, a] = std::array::from_fn(|channel| {
                        // Numbers outside of what fits are set to the nearest that does.
                        (first[channel] + (end[channel] - first[channel]) * part).round() as u8
                    });
                    *pixel = blend(*pixel, Color32::from_rgba_premultiplied(r, g, b, a));
                }
            }
            Self::Letters {
                color,
                corners,
                texture,
            } => {
                let first = mix(corners, edges, left, row);
                let end = mix(corners, edges, last, row);
                for (place, pixel) in pixels.iter_mut().enumerate() {
                    let part = place as f32 / steps;
                    let [u, v] =
                        std::array::from_fn(|axis| first[axis] + (end[axis] - first[axis]) * part);
                    let ink = texture.at(u, v);
                    if ink.a() > 0 {
                        *pixel = blend(*pixel, multiply(ink, *color));
                    }
                }
            }
        }
    }
}

/// The value at one pixel, from those at the corners.
fn mix<const N: usize>(corners: &[[f32; N]; 3], edges: &[Edge; 3], x: i64, y: i64) -> [f32; N] {
    let weights = edges.each_ref().map(|edge| edge.weight(x, y));
    std::array::from_fn(|value| {
        (corners.iter().zip(weights))
            .map(|(corner, weight)| corner[value] * weight)
            .sum()
    })
}

fn pack(color: Color32) -> u32 {
    let [r, g, b, _] = color.to_array();
    u32::from_be_bytes([0, r, g, b])
}

/// `x * y / 255`, rounded.
fn scale(x: u32, y: u32) -> u32 {
    let product = x * y + 128;
    (product + (product >> 8)) >> 8
}

fn multiply(one: Color32, other: Color32) -> Color32 {
    let (one, other) = (one.to_array(), other.to_array());
    let [r, g, b, a] = std::array::from_fn(|channel| {
        scale(u32::from(one[channel]), u32::from(other[channel])) as u8
    });
    Color32::from_rgba_premultiplied(r, g, b, a)
}

/// Puts a color, which is multiplied with its opacity already, over what is there.
fn blend(under: u32, over: Color32) -> u32 {
    let [r, g, b, a] = over.to_array().map(u32::from);
    let shine = 255 - a;
    let channel = |shift: u32, over: u32| {
        let mixed = (over + scale(under >> shift & 255, shine)).min(255);
        mixed << shift
    };
    channel(16, r) | channel(8, g) | channel(0, b)
}

#[cfg(test)]
mod tests {
    use egui::epaint::{ImageDelta, Mesh};
    use egui::{ColorImage, TextureOptions, pos2, vec2};

    use super::*;

    const RED: u32 = 0x00ff_0000;
    const RED_GLASS: Color32 = Color32::from_rgba_premultiplied(120, 0, 0, 120);

    struct Picture {
        pixels: Vec<u32>,
        width: usize,
    }

    impl Picture {
        fn of(width: usize, height: usize, scale: f32, clip: Rect, mesh: Mesh) -> Self {
            Self::with(width, height, scale, clip, mesh, &Textures::default())
        }

        fn with(
            width: usize,
            height: usize,
            scale: f32,
            clip_rect: Rect,
            mesh: Mesh,
            textures: &Textures,
        ) -> Self {
            let mut pixels = vec![0; width * height];
            let mut canvas = Canvas {
                pixels: &mut pixels,
                width,
                rows: 0..height,
            };
            let primitive = Primitive::Mesh(mesh);
            let all = [ClippedPrimitive {
                clip_rect,
                primitive,
            }];
            canvas.draw(&all, scale, textures);
            Self { pixels, width }
        }

        fn at(&self, x: usize, y: usize) -> u32 {
            self.pixels[y * self.width + x]
        }

        fn count(&self, color: u32) -> usize {
            self.pixels.iter().filter(|pixel| **pixel == color).count()
        }
    }

    fn triangles(corners: &[(f32, f32)], color: Color32) -> Mesh {
        let mut mesh = Mesh::default();
        for (x, y) in corners {
            mesh.vertices.push(Vertex::untextured(pos2(*x, *y), color));
        }
        mesh.indices = (0..corners.len() as u32).collect();
        mesh
    }

    fn rectangle(rect: Rect, color: Color32) -> Mesh {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(rect, color);
        mesh
    }

    #[test]
    fn a_picture_in_parts_is_the_same() {
        let mut mesh = triangles(&[(1.3, 0.2), (9.7, 4.9), (2.1, 11.6)], RED_GLASS);
        mesh.append(rectangle(
            Rect::from_min_max(pos2(3.0, 2.5), pos2(8.0, 10.5)),
            Color32::from_white_alpha(90),
        ));
        let all = [ClippedPrimitive {
            clip_rect: Rect::from_min_max(pos2(0.0, 1.0), pos2(9.0, 11.0)),
            primitive: Primitive::Mesh(mesh),
        }];
        let (width, height) = (15, 18);
        let picture = |rows: usize| {
            let mut pixels = vec![0; width * height];
            for (place, pixels) in pixels.chunks_mut(width * rows).enumerate() {
                let first = place * rows;
                let rows = first..first + pixels.len() / width;
                let mut canvas = Canvas {
                    pixels,
                    width,
                    rows,
                };
                canvas.draw(&all, 1.5, &Textures::default());
            }
            pixels
        };
        let whole = picture(height);
        assert!(whole.iter().any(|pixel| *pixel != 0));
        for rows in [1, 5, 7] {
            assert!(picture(rows) == whole);
        }
    }

    #[test]
    fn rectangles_cover_exactly_their_pixels() {
        for scale in [1.0, 1.25, 1.5, 2.0, 3.0] {
            let rect = Rect::from_min_size(pos2(4.0, 8.0), vec2(12.0, 4.0));
            let picture = Picture::of(
                80,
                80,
                scale,
                Rect::EVERYTHING,
                rectangle(rect, Color32::RED),
            );
            assert_eq!(picture.count(RED), (48.0 * scale * scale) as usize);
            let (left, top) = ((4.0 * scale) as usize, (8.0 * scale) as usize);
            assert_eq!(picture.at(left, top), RED);
            assert_eq!(picture.at(left - 1, top), 0);
            assert_eq!(picture.at(left, top - 1), 0);
        }
    }

    #[test]
    fn neighbours_share_no_pixel_and_leave_no_gap() {
        // A fan around a point that isn't on any pixel, half see-through. A pixel that is drawn twice
        // would be brighter, and one that is left out would be black.
        let half = Color32::from_rgba_premultiplied(100, 0, 0, 100);
        let around = [
            (0.0, 0.0),
            (13.0, 0.0),
            (40.0, 0.0),
            (40.0, 21.5),
            (40.0, 40.0),
            (7.3, 40.0),
            (0.0, 40.0),
            (0.0, 11.1),
        ];
        let center = (17.37, 19.81);
        let mut corners = Vec::new();
        for (place, corner) in around.iter().enumerate() {
            let next = around[(place + 1) % around.len()];
            // Every second one the other way around.
            let pair = if place % 2 == 0 {
                [*corner, next]
            } else {
                [next, *corner]
            };
            corners.extend([center, pair[0], pair[1]]);
        }
        let picture = Picture::of(40, 40, 1.0, Rect::EVERYTHING, triangles(&corners, half));
        assert_eq!(picture.count(0x0064_0000), 1600);
    }

    #[test]
    fn nothing_is_drawn_outside() {
        let clip = Rect::from_min_max(pos2(2.0, 3.0), pos2(5.0, 9.0));
        let everywhere = [(-1e9, -1e9), (1e9, -1e9), (0.0, 1e9)];
        let picture = Picture::of(10, 10, 1.0, clip, triangles(&everywhere, Color32::RED));
        assert_eq!(picture.count(RED), 18);
        assert_eq!(picture.at(2, 3), RED);
        assert_eq!(picture.at(5, 3), 0);
        for clip in [
            Rect::EVERYTHING,
            Rect::NOTHING,
            Rect::from_min_max(pos2(-9.0, -9.0), pos2(99.0, 99.0)),
            Rect::from_min_max(pos2(f32::NAN, 0.0), pos2(9.0, f32::NAN)),
        ] {
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX] {
                let corners = [(bad, 0.0), (5.0, bad), (0.0, 5.0)];
                let _ = Picture::of(10, 10, 1.5, clip, triangles(&corners, Color32::RED));
            }
        }
        // Corners that don't exist, and flat ones.
        let mut mesh = triangles(&[(0.0, 0.0), (9.0, 0.0), (0.0, 9.0)], Color32::RED);
        mesh.indices = vec![0, 1, 7, 0, 0, 1, 2];
        let picture = Picture::of(10, 10, 1.0, Rect::EVERYTHING, mesh);
        assert_eq!(picture.count(0), 100);
    }

    #[test]
    fn colors_change_evenly() {
        let mut mesh = rectangle(
            Rect::from_min_size(pos2(0.0, 0.0), vec2(256.0, 4.0)),
            Color32::BLACK,
        );
        for vertex in &mut mesh.vertices {
            if vertex.pos.x > 0.0 {
                vertex.color = Color32::WHITE;
            }
        }
        let picture = Picture::of(256, 4, 1.0, Rect::EVERYTHING, mesh);
        for y in 0..4 {
            for x in 0..256 {
                let level = picture.at(x, y) & 255;
                assert!(level.abs_diff(x as u32) <= 1, "{level} at {x}");
            }
        }
    }

    #[test]
    fn see_through_colors_are_mixed() {
        assert_eq!(
            blend(0x00ff_ffff, Color32::from_black_alpha(128)),
            0x007f_7f7f
        );
        assert_eq!(blend(0x0012_3456, Color32::TRANSPARENT), 0x0012_3456);
        assert_eq!(blend(0x0012_3456, Color32::RED), RED);
        // Wrong colors, with more light than their opacity allows, stay in their own channel.
        let wrong = Color32::from_rgba_premultiplied(255, 0, 255, 0);
        assert_eq!(blend(0x00ff_00ff, wrong), 0x00ff_00ff);
    }

    #[test]
    fn letters_are_copied_pixel_by_pixel() {
        let id = TextureId::default();
        let options = TextureOptions::LINEAR;
        let white = ColorImage::filled([8, 8], Color32::WHITE);
        let mut letter = ColorImage::filled([3, 2], Color32::TRANSPARENT);
        letter[(1, 0)] = Color32::WHITE;
        letter[(2, 1)] = Color32::WHITE;
        let mut delta = TexturesDelta::default();
        delta.push(id, ImageDelta::full(white, options));
        delta.push(id, ImageDelta::partial([4, 5], letter, options));
        let mut textures = Textures::default();
        textures.apply(&mut delta);
        assert!(delta.is_empty());

        let mut mesh = Mesh::with_texture(id);
        let uv = Rect::from_min_max(pos2(4.0 / 8.0, 5.0 / 8.0), pos2(7.0 / 8.0, 7.0 / 8.0));
        mesh.add_rect_with_uv(
            Rect::from_min_size(pos2(2.0, 2.0), vec2(3.0, 2.0)),
            uv,
            Color32::RED,
        );
        let picture = Picture::with(8, 8, 1.0, Rect::EVERYTHING, mesh, &textures);
        assert_eq!(picture.count(RED), 2);
        assert_eq!(picture.at(3, 2), RED);
        assert_eq!(picture.at(4, 3), RED);
    }
}
