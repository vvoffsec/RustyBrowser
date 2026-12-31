//! Puts the bar's pixels, which are drawn in ordinary memory, into the window.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use egui::Color32;
use glow::HasContext;
use servo::{RenderingContext, WindowRenderingContext};
use winit::dpi::PhysicalSize;

/// The bar as the graphics card has it.
pub struct Picture {
    window: Rc<WindowRenderingContext>,
    gl: Arc<glow::Context>,
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
    size: PhysicalSize<u32>,
}

impl Picture {
    pub fn new(window: &Rc<WindowRenderingContext>) -> Result<Self, String> {
        let _ = window.make_current();
        let gl = window.glow_gl_api();
        // SAFETY: the window's context is the current one. The new objects are bound and set up
        // before anything uses them.
        unsafe {
            let texture = gl.create_texture()?;
            let framebuffer = gl.create_framebuffer()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for side in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, side, glow::NEAREST as i32);
            }
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
            Ok(Self {
                window: window.clone(),
                gl,
                texture,
                framebuffer,
                size: PhysicalSize::default(),
            })
        }
    }

    /// Every row has to be set after this.
    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        self.size = size;
        // Another window may have been drawn last.
        let _ = self.window.make_current();
        // SAFETY: as in `new`. There are no pixels to read yet.
        unsafe {
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            self.gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                size.width as i32,
                size.height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Takes new pixels for these rows, counted from the top, with one `0x00RRGGBB` for each.
    pub fn set(&mut self, pixels: &[u32], rows: Range<u32>) {
        assert_eq!(pixels.len(), self.size.width as usize * rows.len());
        assert!(rows.end <= self.size.height);
        let _ = self.window.make_current();
        let bytes: Vec<u8> = pixels
            .iter()
            .flat_map(|pixel| {
                let [_, r, g, b] = pixel.to_be_bytes();
                [r, g, b, 255]
            })
            .collect();
        // SAFETY: as in `new`. There are four bytes for each pixel of the rows, and the texture has
        // these rows, as checked above.
        unsafe {
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            self.gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            self.gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            self.gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                rows.start as i32,
                self.size.width as i32,
                rows.len() as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&bytes)),
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Copies the rows above `end` to the top of the window, which has to be ready for drawing. If
    /// there is a color, that fills the rest.
    pub fn draw(&self, window: PhysicalSize<u32>, end: u32, rest: Option<Color32>) {
        // SAFETY: as in `new`.
        unsafe {
            self.gl.disable(glow::SCISSOR_TEST);
            if let Some(color) = rest {
                let [r, g, b, _] = color.to_array().map(|part| f32::from(part) / 255.0);
                self.gl.clear_color(r, g, b, 1.0);
                self.gl.clear(glow::COLOR_BUFFER_BIT);
            }
        }
        self.copy(window, 0..end, [0, 0], 0);
    }

    /// Copies these rows over what is in the window, so that their first pixel is at `place`. It
    /// leaves out what is outside of the round corners of the whole picture.
    pub fn draw_over(
        &self,
        window: PhysicalSize<u32>,
        rows: Range<u32>,
        place: [i32; 2],
        round: u32,
    ) {
        for (part, cut) in parts(rows.clone(), self.size.height, round) {
            let down = (part.start - rows.start) as i32;
            self.copy(window, part, [place[0], place[1] + down], cut);
        }
    }

    /// `cut` is how many pixels are left out at both ends of each row.
    fn copy(&self, window: PhysicalSize<u32>, rows: Range<u32>, place: [i32; 2], cut: u32) {
        let (left, right) = (cut as i32, self.size.width as i32 - cut as i32);
        let height = rows.len() as i32;
        let top = window.height as i32 - place[1];
        // SAFETY: as in `new`.
        unsafe {
            self.gl.disable(glow::SCISSOR_TEST);
            (self.gl).bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.framebuffer));
            // OpenGL counts rows from the bottom.
            self.gl.blit_framebuffer(
                left,
                rows.start as i32,
                right,
                rows.end as i32,
                place[0] + left,
                top,
                place[0] + right,
                top - height,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
        }
    }
}

/// Splits rows of a picture with round corners into those that can be copied together, with how many
/// pixels to leave out at both ends of each.
fn parts(rows: Range<u32>, height: u32, round: u32) -> Vec<(Range<u32>, u32)> {
    let round = round.min(height / 2);
    let mut parts: Vec<(Range<u32>, u32)> = Vec::new();
    for row in rows {
        // From the center of the row to where the straight side begins.
        let to_edge = row.min(height.saturating_sub(row + 1));
        let up = (round.saturating_sub(to_edge) as f32 - 0.5).max(0.0);
        let radius = round as f32;
        let cut = (radius - (radius * radius - up * up).sqrt()).round() as u32;
        match parts.last_mut() {
            Some((part, last)) if *last == cut => part.end = row + 1,
            _ => parts.push((row..row + 1, cut)),
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_corners_leave_out_less_and_less() {
        assert_eq!(parts(0..50, 50, 0), [(0..50, 0)]);
        let parts = parts(0..50, 50, 10);
        let cuts: Vec<_> = parts.iter().map(|(_, cut)| *cut).collect();
        let half = cuts.len() / 2;
        assert!(cuts[..=half].is_sorted_by(|a, b| a > b), "{cuts:?}");
        assert!(cuts.iter().eq(cuts.iter().rev()), "{cuts:?}");
        assert_eq!(cuts[half], 0);
        assert!(cuts[0] >= 5 && cuts[0] < 10);
        let rows: u32 = parts.iter().map(|(rows, _)| rows.len() as u32).sum();
        assert_eq!(rows, 50);
    }
}
