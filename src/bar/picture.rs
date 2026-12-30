//! Puts the bar's pixels, which are drawn in ordinary memory, into the window.

use std::ops::Range;
use std::sync::Arc;

use egui::Color32;
use glow::HasContext;
use servo::RenderingContext;
use winit::dpi::PhysicalSize;

/// The bar as the graphics card has it.
pub struct Picture {
    gl: Arc<glow::Context>,
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
    size: PhysicalSize<u32>,
}

impl Picture {
    pub fn new(window: &impl RenderingContext) -> Result<Self, String> {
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
        let (width, height) = (self.size.width as i32, end as i32);
        let top = window.height as i32;
        // SAFETY: as in `new`.
        unsafe {
            self.gl.disable(glow::SCISSOR_TEST);
            if let Some(color) = rest {
                let [r, g, b, _] = color.to_array().map(|part| f32::from(part) / 255.0);
                self.gl.clear_color(r, g, b, 1.0);
                self.gl.clear(glow::COLOR_BUFFER_BIT);
            }
            (self.gl).bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.framebuffer));
            // OpenGL counts rows from the bottom.
            self.gl.blit_framebuffer(
                0,
                0,
                width,
                height,
                0,
                top,
                width,
                top - height,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
        }
    }
}
