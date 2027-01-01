//! The bar at the top of the window, with the tabs and the address. The browser draws it itself, and
//! pages are only drawn below it, so no page can change or cover what it says.

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use egui::epaint::{ClippedPrimitive, Primitive};
use egui::{Rangef, Rect, ViewportId};
use servo::WindowRenderingContext;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::window::{Theme, Window};

use crate::less_motion::wants_less_motion;
use picture::Picture;
use raster::{Canvas, Textures};
use view::View;
pub use view::{
    Capture, GROUP_COLORS, Mark, Order, SUGGESTIONS, Shown, Sound, Suggestion, Tab, group_color,
};

// The vault's window has the same look, and more in it.
#[allow(dead_code)]
#[path = "../../vault/src/window/look.rs"]
pub mod look;
#[allow(dead_code)]
#[path = "../../vault/src/window/motion.rs"]
pub mod motion;
pub mod picture;
#[allow(dead_code)]
#[path = "../../vault/src/window/raster.rs"]
pub mod raster;
#[cfg(test)]
mod tests;
mod view;

/// If egui wants the next picture sooner than this, something moves.
pub const SOON: Duration = Duration::from_millis(100);

pub struct Bar {
    window: Rc<Window>,
    view: View,
    input: egui_winit::State,
    textures: Textures,
    primitives: Vec<ClippedPrimitive>,
    picture: Picture,
    size: PhysicalSize<u32>,
    /// The part from top to bottom, in points, where the picture on the graphics card is an old one.
    changed: Rangef,
}

impl Bar {
    pub fn new(window: Rc<Window>, context: &Rc<WindowRenderingContext>) -> Result<Self, String> {
        let theme = window.theme();
        let view = View::new(theme == Some(Theme::Dark), wants_less_motion());
        let scale = Some(window.scale_factor() as f32);
        let input = egui_winit::State::new(
            view.context.clone(),
            ViewportId::ROOT,
            &window,
            scale,
            theme,
            None,
        );
        Ok(Self {
            window,
            view,
            input,
            textures: Textures::default(),
            primitives: Vec::new(),
            picture: Picture::new(context)?,
            size: PhysicalSize::default(),
            changed: Rangef::NOTHING,
        })
    }

    /// In pixels. Pages are only drawn below that.
    pub fn height(&self) -> u32 {
        self.pixels(self.view.height())
    }

    /// Where the bar ends now, which can be further down, over the page.
    pub fn end(&self) -> u32 {
        let [_, end] = self.view.heights();
        self.pixels(end - self.view.hidden())
    }

    fn pixels(&self, points: f32) -> u32 {
        (f64::from(points) * self.window.scale_factor()).round() as u32
    }

    pub fn has_keyboard(&self) -> bool {
        self.view.has_keyboard()
    }

    /// Whether the person can write an address, but hasn't yet.
    pub fn has_empty_address(&self) -> bool {
        self.view.has_empty_address()
    }

    /// The name of the pinned tab under the mouse, and its place.
    pub fn hint(&self) -> Option<(String, Rect)> {
        self.view.hint.clone()
    }

    /// Where the button for logins is, in points.
    pub fn login_button(&self) -> Rect {
        self.view.login_button
    }

    pub fn edit(&mut self, text: &str) {
        self.view.edit(text);
    }

    pub fn search(&mut self) {
        self.view.search();
    }

    pub fn step(&mut self, by: i32) {
        self.view.step(by);
    }

    pub fn leave(&mut self) {
        self.view.leave();
    }

    /// Takes an event that is meant for the bar, or for the whole window.
    pub fn hear(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::ThemeChanged(theme) => self.view.set_dark(*theme == Theme::Dark),
            // The person may come back from the system's settings.
            WindowEvent::Focused(true) => self.view.set_still(wants_less_motion()),
            _ => {}
        }
        let _ = self.input.on_window_event(&self.window, event);
    }

    /// Works out the bar again. Returns what the person wants, and whether something moves, so that
    /// there has to be another picture.
    pub fn update(&mut self, shown: &Shown) -> (Vec<Order>, bool) {
        let input = self.input.take_egui_input(&self.window);
        let (mut output, orders) = self.view.show(input, shown);
        if !output.textures_delta.is_empty() {
            self.changed = Rangef::EVERYTHING;
        }
        self.textures.apply(&mut output.textures_delta);
        let scale = output.pixels_per_point;
        let primitives = self.view.context.tessellate(output.shapes, scale);
        let changed = difference(&primitives, &self.primitives);
        self.changed = Rangef::new(
            self.changed.min.min(changed.min),
            self.changed.max.max(changed.max),
        );
        self.primitives = primitives;
        (self.input).handle_platform_output(&self.window, output.platform_output);
        let viewport = output.viewport_output.get(&ViewportId::ROOT);
        let moves = viewport.is_some_and(|viewport| viewport.repaint_delay < SOON);
        (orders, moves)
    }

    /// Draws the bar over the page, or the empty page too if `is_empty`. The window has to be ready
    /// for that.
    pub fn draw(&mut self, window: PhysicalSize<u32>, is_empty: bool) {
        let [height, end] = self
            .view
            .heights()
            .map(|it| self.pixels(it).min(window.height));
        let size = PhysicalSize::new(window.width, height);
        if self.size != size {
            self.size = size;
            self.picture.resize(size);
            self.changed = Rangef::EVERYTHING;
        }
        let scale = self.window.scale_factor() as f32;
        let rows = rows(self.changed, scale, size.height);
        if !rows.is_empty() {
            let mut pixels = vec![0; size.width as usize * rows.len()];
            let mut canvas = Canvas {
                pixels: &mut pixels,
                width: size.width as usize,
                rows: rows.start as usize..rows.end as usize,
            };
            canvas.draw(&self.primitives, scale, &self.textures);
            self.picture.set(&pixels, rows);
        }
        self.changed = Rangef::NOTHING;
        let rest = is_empty.then(|| look::Look::when(self.view.is_dark).page);
        let end = end.min(height);
        let start = self.pixels(self.view.hidden()).min(end);
        self.picture.draw(window, start..end, rest);
    }
}

/// The rows of pixels that this part from top to bottom touches.
fn rows(part: Rangef, scale: f32, height: u32) -> Range<u32> {
    // Numbers below zero become zero.
    let start = (part.min * scale).floor() as u32;
    let end = (part.max * scale).ceil() as u32;
    start.min(height)..end.min(height)
}

/// Where two pictures aren't the same, from top to bottom. Mostly only something small moves.
fn difference(one: &[ClippedPrimitive], other: &[ClippedPrimitive]) -> Rangef {
    if one.len() != other.len() {
        return Rangef::EVERYTHING;
    }
    let mut all = Rangef::NOTHING;
    for (one, other) in one.iter().zip(other) {
        let (Primitive::Mesh(mesh), Primitive::Mesh(other_mesh)) =
            (&one.primitive, &other.primitive)
        else {
            return Rangef::EVERYTHING;
        };
        if one.clip_rect == other.clip_rect && mesh == other_mesh {
            continue;
        }
        for (clip, mesh) in [(one.clip_rect, mesh), (other.clip_rect, other_mesh)] {
            let part = mesh.calc_bounds().y_range().intersection(clip.y_range());
            if part.min < part.max {
                all = Rangef::new(all.min.min(part.min), all.max.max(part.max));
            }
        }
    }
    all
}
