//! Draws over the page in front: lists and menus, questions, and short notes. The browser draws all of
//! it itself, and pages only say what a list or a question contains.

use std::rc::Rc;
use std::time::{Duration, Instant};

use egui::epaint::ClippedShape;
use egui::{Pos2, RawInput, Rect, TexturesDelta, ViewportId, vec2};
use servo::WindowRenderingContext;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::window::{Theme, Window};

use crate::bar::SOON;
use crate::bar::look::Look;
use crate::bar::motion;
use crate::bar::picture::Picture;
use crate::bar::raster::{Canvas, Textures};
use crate::less_motion::wants_less_motion;
pub use calendar::Calendar;
pub use view::{
    Answer, Bookmark, Choices, Collection, Color, Deed, Field, Files, Line, List, NameForm, Named,
    Page, Places, Question, Row, Spot, Start, What, Wish,
};

mod calendar;
#[cfg(test)]
mod tests;
mod view;

/// How long a question is on the screen before it can be answered. What the person did just before
/// was meant for the page.
const TIME_TO_READ: Duration = Duration::from_millis(500);
/// The same for the menu, where the person already knows what is in it.
const TIME_TO_SEE: Duration = Duration::from_millis(200);

/// A picture that can be anywhere in the window.
struct Sheet {
    window: Rc<Window>,
    textures: Textures,
    picture: Picture,
    size: PhysicalSize<u32>,
    /// In pixels of the window.
    place: [i32; 2],
}

impl Sheet {
    fn new(window: Rc<Window>, context: &Rc<WindowRenderingContext>) -> Result<Self, String> {
        Ok(Self {
            window,
            textures: Textures::default(),
            picture: Picture::new(context)?,
            size: PhysicalSize::default(),
            place: [0, 0],
        })
    }

    fn scale(&self) -> f32 {
        self.window.scale_factor() as f32
    }

    /// Takes the part `place` of a picture of the window, in points.
    fn take(
        &mut self,
        context: &egui::Context,
        mut shapes: Vec<ClippedShape>,
        textures: &mut TexturesDelta,
        place: Rect,
    ) {
        self.textures.apply(textures);
        let scale = self.scale();
        let pixels = |points: f32| (points * scale).round() as i32;
        self.place = [pixels(place.left()), pixels(place.top())];
        let size = |from, to| pixels(to).saturating_sub(pixels(from)).clamp(1, 8192) as u32;
        let size = PhysicalSize::new(
            size(place.left(), place.right()),
            size(place.top(), place.bottom()),
        );
        if self.size != size {
            self.size = size;
            self.picture.resize(size);
        }
        let start = vec2(self.place[0] as f32, self.place[1] as f32) / scale;
        for shape in &mut shapes {
            shape.clip_rect = shape.clip_rect.translate(-start);
            shape.shape.translate(-start);
        }
        let mut pixels = vec![0; size.width as usize * size.height as usize];
        let mut canvas = Canvas {
            pixels: &mut pixels,
            width: size.width as usize,
            rows: 0..size.height as usize,
        };
        // The corners are cut off along this line, which mustn't shine through black.
        let is_dark = context.global_style().visuals.dark_mode;
        canvas.fill(Look::when(is_dark).line);
        canvas.draw(&context.tessellate(shapes, scale), scale, &self.textures);
        self.picture.set(&pixels, 0..size.height);
    }

    /// Draws the part of it that has come out so far, from its upper or lower edge.
    fn draw(&self, window: PhysicalSize<u32>, open: f32, is_from_below: bool) {
        let rows = (self.size.height as f32 * open).round() as u32;
        let [left, mut top] = self.place;
        if is_from_below {
            top += (self.size.height - rows) as i32;
        }
        let round = (view::ROUND * self.scale()).round() as u32;
        self.picture.draw_over(window, 0..rows, [left, top], round);
    }
}

/// What the person can answer.
pub struct Over {
    sheet: Sheet,
    context: egui::Context,
    input: egui_winit::State,
    is_still: bool,
    /// Since when the person can see it.
    seen: Option<Instant>,
    /// How long it has to be there before it takes an answer.
    wait: Duration,
    /// The person can write in it.
    has_fields: bool,
    /// Where it is, in points of the window. Nothing while there is nothing.
    place: Option<Rect>,
}

impl Over {
    pub fn new(window: Rc<Window>, context: &Rc<WindowRenderingContext>) -> Result<Self, String> {
        let theme = window.theme();
        let egui = view::new_context(theme == Some(Theme::Dark));
        let scale = Some(window.scale_factor() as f32);
        let input =
            egui_winit::State::new(egui.clone(), ViewportId::ROOT, &window, scale, theme, None);
        Ok(Self {
            sheet: Sheet::new(window, context)?,
            context: egui,
            input,
            is_still: wants_less_motion(),
            seen: None,
            wait: TIME_TO_READ,
            has_fields: false,
            place: None,
        })
    }

    /// Something else is shown from now on, or nothing.
    pub fn change(&mut self) {
        self.place = None;
        self.seen = None;
        // How far the last list was scrolled, and which field had the keyboard.
        self.context.data_mut(|data| data.clear());
        // The key that answered the last one may have come up when there was nothing here.
        self.context.input_mut(|input| input.keys_down.clear());
        self.context.memory_mut(|memory| {
            if let Some(focused) = memory.focused() {
                memory.surrender_focus(focused);
            }
        });
    }

    pub fn contains(&self, pixel: Pos2) -> bool {
        let point = pixel / self.sheet.scale();
        self.place.is_some_and(|place| place.contains(point))
    }

    pub fn has_keyboard(&self) -> bool {
        self.context.memory(|memory| memory.focused().is_some())
    }

    /// Takes an event that is meant for it, or for the whole window.
    pub fn hear(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::ThemeChanged(theme) => {
                Look::when(*theme == Theme::Dark).apply(&self.context);
            }
            WindowEvent::Focused(true) => self.is_still = wants_less_motion(),
            // Whoever still writes or clicks hasn't read it yet.
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                self.wait_again();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => self.wait_again(),
            _ => {}
        }
        let _ = self.input.on_window_event(&self.sheet.window, event);
    }

    fn wait_again(&mut self) {
        // Nobody should have to wait after filling in a field quickly.
        if !self.has_fields && self.seen.is_some_and(|seen| seen.elapsed() < self.wait) {
            self.seen = Some(Instant::now());
        }
    }

    /// Works it out again. `room` is where the page is, in points. Returns the answer, and whether
    /// something moves, so that there has to be another picture.
    pub fn update(&mut self, what: &mut What, room: Rect) -> (Option<Answer>, bool) {
        self.wait = match what {
            What::Question(_) => TIME_TO_READ,
            What::List(_)
            | What::Color(_)
            | What::Date(_)
            | What::Files(_)
            | What::Places(_)
            | What::Bookmark(_)
            | What::Name(_)
            | What::Settings(_)
            | What::Start(_) => TIME_TO_SEE,
        };
        self.has_fields = what.has_fields();
        let seen = self.seen.map_or(Duration::ZERO, |seen| seen.elapsed());
        let ready = (seen.as_secs_f32() / self.wait.as_secs_f32()).min(1.0);
        let input = self.input.take_egui_input(&self.sheet.window);
        let (mut output, place, answer) =
            view::show(&self.context, input, what, room, ready, self.is_still);
        self.place = Some(place);
        self.sheet.take(
            &self.context,
            output.shapes,
            &mut output.textures_delta,
            place,
        );
        (self.input).handle_platform_output(&self.sheet.window, output.platform_output);
        let viewport = output.viewport_output.get(&ViewportId::ROOT);
        let moves = viewport.is_some_and(|viewport| viewport.repaint_delay < SOON);
        (answer, moves || ready < 1.0)
    }

    /// Draws it over the page. Returns whether it still comes out of its place.
    pub fn draw(&mut self, window: PhysicalSize<u32>, what: &What) -> bool {
        let seen = *self.seen.get_or_insert_with(Instant::now);
        // A question is there at once, or somebody could click where its button is about to be.
        let open = match what {
            What::List(_)
            | What::Date(_)
            | What::Files(_)
            | What::Places(_)
            | What::Bookmark(_)
            | What::Name(_)
            | What::Settings(_)
                if !self.is_still =>
            {
                progress(seen)
            }
            _ => 1.0,
        };
        self.sheet.draw(window, motion::ease(open), false);
        open < 1.0
    }

    /// Draws all of it that is below this row of the window.
    pub fn draw_below(&mut self, window: PhysicalSize<u32>, end: u32) {
        self.seen.get_or_insert_with(Instant::now);
        let Sheet { size, place, .. } = self.sheet;
        let above = (end as i32 - place[1]).clamp(0, size.height as i32);
        let place = [place[0], place[1] + above];
        (self.sheet.picture).draw_over(window, above as u32..size.height, place, 0);
    }
}

/// How much of the time has passed that something needs to come or go.
fn progress(since: Instant) -> f32 {
    (since.elapsed().as_secs_f32() / motion::CHANGE).min(1.0)
}

/// A short text that nobody has to answer, such as where a link leads.
pub struct Note {
    sheet: Sheet,
    context: egui::Context,
    is_still: bool,
    shown: Option<(String, Spot)>,
    /// Since when it comes, or goes.
    since: Instant,
    goes: bool,
}

impl Note {
    pub fn new(window: Rc<Window>, context: &Rc<WindowRenderingContext>) -> Result<Self, String> {
        Ok(Self {
            context: view::new_context(window.theme() == Some(Theme::Dark)),
            sheet: Sheet::new(window, context)?,
            is_still: wants_less_motion(),
            shown: None,
            since: Instant::now(),
            goes: false,
        })
    }

    pub fn hear(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::ThemeChanged(theme) => {
                Look::when(*theme == Theme::Dark).apply(&self.context);
                self.shown = None;
            }
            WindowEvent::ScaleFactorChanged { .. } => self.shown = None,
            WindowEvent::Focused(true) => self.is_still = wants_less_motion(),
            _ => {}
        }
    }

    /// Shows this from now on, or nothing.
    pub fn show(&mut self, note: Option<(String, Spot)>, room: Rect) {
        let Some(note) = note else {
            if self.shown.is_some() && !std::mem::replace(&mut self.goes, true) {
                self.since = Instant::now();
            }
            return;
        };
        let is_other_place = (self.shown.as_ref()).is_none_or(|(_, spot)| {
            std::mem::discriminant(spot) != std::mem::discriminant(&note.1)
        });
        if std::mem::take(&mut self.goes) || is_other_place {
            self.since = Instant::now();
        }
        if self.shown.as_ref() == Some(&note) {
            return;
        }
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(Pos2::ZERO, room.max)),
            viewports: std::iter::once((
                ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(self.sheet.scale()),
                    ..Default::default()
                },
            ))
            .collect(),
            ..RawInput::default()
        };
        let (mut output, place) = view::show_note(&self.context, input, &note.0, note.1, room);
        self.sheet.take(
            &self.context,
            output.shapes,
            &mut output.textures_delta,
            place,
        );
        self.shown = Some(note);
    }

    /// Draws it over the page. Returns whether it still comes or goes.
    pub fn draw(&mut self, window: PhysicalSize<u32>) -> bool {
        let Some((_, spot)) = &self.shown else {
            return false;
        };
        let part = if self.is_still {
            1.0
        } else {
            progress(self.since)
        };
        let open = motion::ease(if self.goes { 1.0 - part } else { part });
        self.sheet.draw(window, open, *spot == Spot::Corner);
        if self.goes && part == 1.0 {
            self.shown = None;
        }
        part < 1.0
    }
}
