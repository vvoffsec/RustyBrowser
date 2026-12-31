//! What appears over a page: lists, questions and short notes. This part knows nothing of the window
//! and of pages.

use egui::color_picker::{Alpha, color_picker_color32};
use egui::{
    Align2, Color32, Event, FontId, FullOutput, Id, Key, Layout, Pos2, RawInput, Rect,
    ScrollArea, Sense, Shape, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, Vec2, pos2, vec2,
};

use crate::bar::look::{self, Icon, Kind, Look};
use crate::bar::motion::{IsStill, Ready};

/// How round the corners are, in points.
pub const ROUND: f32 = 10.0;
/// Questions begin this far up in the bar. No page can draw there, so nothing in a page can look like
/// a question of the browser.
const OVER_BAR: f32 = 8.0;
const LINE: f32 = 30.0;
const GAP: f32 = 9.0;
const EDGE: f32 = 6.0;
const FONT: FontId = FontId::proportional(14.5);
/// About how large the box with the colors is.
const COLORS: Vec2 = vec2(292.0, 380.0);
/// Letters that come one after the other this quickly, in seconds, are the start of one word.
const ONE_WORD: f64 = 1.0;

pub enum What {
    List(List),
    Question(Question),
    /// The second is what it belongs to, in points of the window.
    Color(Color32, Rect),
}

/// A list of choices: of a page, or the menu for what is under the mouse.
pub struct List {
    pub lines: Vec<Line>,
    /// The keys of the lines that are chosen now.
    pub chosen: Vec<usize>,
    pub takes_several: bool,
    /// What it belongs to, in points of the window.
    pub beside: Rect,
    /// The line that the arrow keys or the mouse are at.
    at: Option<usize>,
    /// The person went there with the keys, so it has to be in sight.
    is_far: bool,
    typed: String,
    typed_at: f64,
}

pub enum Line {
    Choice {
        key: usize,
        text: String,
        is_enabled: bool,
        /// It belongs to the heading above it.
        is_inset: bool,
    },
    Heading(String),
    Gap,
}

#[derive(Default)]
pub struct Question {
    /// Who asks. This is in the browser's own words.
    pub title: String,
    /// What the page says.
    pub text: String,
    pub warning: Option<String>,
    pub fields: Vec<Field>,
    pub yes: &'static str,
    pub no: Option<&'static str>,
    /// Whether the person wants no more questions. Nothing if that isn't a choice yet.
    pub is_last: Option<bool>,
}

pub struct Field {
    /// Without a name, the text above says what it's for.
    pub name: &'static str,
    pub text: String,
    pub is_secret: bool,
}

#[derive(Debug, PartialEq)]
pub enum Answer {
    Picked(Vec<usize>),
    Yes,
    No,
}

impl What {
    /// The answer if the person goes elsewhere.
    pub fn leave(&mut self) -> Answer {
        match self {
            Self::List(list) => list.close(),
            _ => Answer::No,
        }
    }
}

impl List {
    pub fn new(lines: Vec<Line>, chosen: Vec<usize>, takes_several: bool, beside: Rect) -> Self {
        let is_chosen =
            |line: &Line| matches!(line, Line::Choice { key, .. } if chosen.contains(key));
        Self {
            at: lines.iter().position(is_chosen),
            lines,
            chosen,
            takes_several,
            beside,
            is_far: true,
            typed: String::new(),
            typed_at: 0.0,
        }
    }

    fn can_choose(&self, line: usize) -> bool {
        matches!(
            self.lines.get(line),
            Some(Line::Choice {
                is_enabled: true,
                ..
            })
        )
    }

    /// Goes on by so many choices, or as far as there are any.
    fn step(&mut self, by: isize) {
        let choices: Vec<_> = (0..self.lines.len())
            .filter(|line| self.can_choose(*line))
            .collect();
        let Some(last) = choices.len().checked_sub(1) else {
            return;
        };
        let place = match self.at.map(|at| choices.binary_search(&at)) {
            Some(Ok(place)) => place.saturating_add_signed(by).min(last),
            // Between two of them, the way down leads to the second one.
            Some(Err(place)) if by > 0 => place.min(last),
            Some(Err(place)) => place.saturating_sub(1),
            None if by > 0 => 0,
            None => last,
        };
        self.at = Some(choices[place]);
        self.is_far = true;
    }

    /// Goes to the next choice that starts with what the person types.
    fn find(&mut self, text: &str, now: f64) {
        if now - self.typed_at > ONE_WORD {
            self.typed.clear();
        }
        self.typed_at = now;
        self.typed += &text.to_lowercase();
        let starts_with = |line: &usize| match &self.lines[*line] {
            Line::Choice { text, .. } => text.trim_start().to_lowercase().starts_with(&self.typed),
            _ => false,
        };
        // The same letter again leads to the next one.
        let start = self.at.map_or(0, |at| {
            at + usize::from(self.typed.chars().count() == 1)
        });
        let count = self.lines.len();
        let found = (0..count)
            .map(|step| (start + step) % count)
            .find(|line| self.can_choose(*line) && starts_with(line));
        if found.is_some() {
            self.at = found;
            self.is_far = true;
        }
    }

    fn pick(&mut self, line: usize) -> Option<Answer> {
        let Some(Line::Choice {
            key,
            is_enabled: true,
            ..
        }) = self.lines.get(line)
        else {
            return None;
        };
        if !self.takes_several {
            return Some(Answer::Picked(vec![*key]));
        }
        match self.chosen.iter().position(|chosen| chosen == key) {
            Some(place) => {
                self.chosen.remove(place);
            }
            None => self.chosen.push(*key),
        }
        None
    }

    fn height(&self) -> f32 {
        self.lines.iter().map(Line::height).sum::<f32>() + 2.0 * EDGE
    }

    fn hear(&mut self, ui: &Ui, ready: f32) -> Option<Answer> {
        let (events, now) = ui.input(|input| (input.events.clone(), input.time));
        for event in events {
            match event {
                Event::Key {
                    key, pressed: true, ..
                } => match key {
                    Key::ArrowDown => self.step(1),
                    Key::ArrowUp => self.step(-1),
                    Key::PageDown => self.step(10),
                    Key::PageUp => self.step(-10),
                    Key::Home => self.step(isize::MIN),
                    Key::End => self.step(isize::MAX),
                    Key::Escape | Key::Tab => return Some(self.close()),
                    Key::Enter if ready < 1.0 => {}
                    Key::Enter if self.takes_several => return Some(self.close()),
                    Key::Enter => {
                        let answer = self.at.and_then(|at| self.pick(at));
                        return Some(answer.unwrap_or(Answer::No));
                    }
                    Key::Space if self.takes_several => {
                        if let Some(at) = self.at {
                            self.pick(at);
                        }
                    }
                    _ => {}
                },
                Event::Text(text) if !(self.takes_several && text == " ") => self.find(&text, now),
                _ => {}
            }
        }
        None
    }

    fn close(&mut self) -> Answer {
        if self.takes_several {
            Answer::Picked(std::mem::take(&mut self.chosen))
        } else {
            Answer::No
        }
    }

    fn show(&mut self, ui: &mut Ui, all: Rect, ready: f32) -> Option<Answer> {
        let mut answer = self.hear(ui, ready);
        let pointer = ui.input(|input| {
            let moves = input.pointer.delta() != Vec2::ZERO;
            input.pointer.latest_pos().filter(|_| moves)
        });
        let inside = all.shrink2(vec2(1.0, EDGE));
        let mut inner = ui.new_child(UiBuilder::new().max_rect(inside));
        let far = std::mem::take(&mut self.is_far).then_some(self.at).flatten();
        ScrollArea::vertical().auto_shrink(false).show_viewport(&mut inner, |ui, _| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let width = ui.available_width();
            let height = self.height() - 2.0 * EDGE;
            let (whole, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
            let seen = ui.clip_rect();
            let mut top = whole.top();
            for line in 0..self.lines.len() {
                let height = self.lines[line].height();
                let rect = Rect::from_min_size(pos2(whole.left(), top), vec2(width, height));
                top += height;
                if far == Some(line) {
                    ui.scroll_to_rect(rect, None);
                }
                if !seen.intersects(rect) {
                    continue;
                }
                if pointer.is_some_and(|at| rect.contains(at)) && self.can_choose(line) {
                    self.at = Some(line);
                }
                let id = Id::unique(("line", line));
                let is_clicked = ui.interact(rect, id, Sense::click()).clicked();
                self.lines[line].show(ui, rect, self.at == Some(line), &self.chosen);
                if is_clicked && ready >= 1.0 {
                    self.at = Some(line);
                    answer = self.pick(line).or(answer.take());
                }
            }
        });
        answer
    }
}

impl Line {
    fn height(&self) -> f32 {
        if matches!(self, Self::Gap) { GAP } else { LINE }
    }

    fn text(&self) -> &str {
        match self {
            Self::Choice { text, .. } | Self::Heading(text) => text,
            Self::Gap => "",
        }
    }

    fn show(&self, ui: &Ui, rect: Rect, is_at: bool, chosen: &[usize]) {
        let look = Look::of(ui);
        let painter = ui.painter();
        let mut left = rect.left() + 14.0;
        let ink = match self {
            Self::Gap => {
                let edge = Stroke::new(1.0, look.line);
                painter.hline(rect.x_range(), rect.center().y, edge);
                return;
            }
            Self::Heading(_) => look.muted,
            Self::Choice {
                key,
                is_enabled,
                is_inset,
                ..
            } => {
                if is_at && *is_enabled {
                    let plate = rect.shrink2(vec2(5.0, 0.0));
                    painter.rect_filled(plate, 6, look.quiet_hovered);
                }
                if chosen.contains(key) {
                    let at = pos2(rect.right() - 20.0, rect.center().y);
                    look::icon(painter, Icon::Check, at, 12.0, look.accent_text);
                }
                left += if *is_inset { 12.0 } else { 0.0 };
                if *is_enabled { look.text } else { look.iron }
            }
        };
        let room = rect.with_min_x(left).with_max_x(rect.right() - 32.0);
        let text = look::readable(ui, self.text()).into_owned();
        let painter = ui.painter_at(room.expand2(vec2(1.0, 0.0)));
        painter.text(room.left_center(), Align2::LEFT_CENTER, text, FONT, ink);
    }
}

impl Question {
    fn show(&mut self, ui: &mut Ui, room: Rect, ready: f32) -> Option<Answer> {
        look::title(ui, &self.title);
        ui.add_space(2.0);
        let mut answer = None;
        if !self.text.is_empty() {
            let height = (room.height() - 260.0).max(60.0);
            ScrollArea::vertical()
                .max_height(height)
                .show(ui, |ui| look::body(ui, &self.text));
        }
        if let Some(warning) = &self.warning {
            look::note(ui, look::Tone::Warning, warning);
        }
        let is_entered = ui.input(|input| {
            let is_enter = |event: &Event| {
                matches!(
                    event,
                    Event::Key {
                        key: Key::Enter,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            };
            input.events.iter().any(is_enter)
        });
        let nothing_focused = ui.memory(|memory| memory.focused().is_none());
        let mut is_yes = is_entered && self.fields.is_empty() && nothing_focused;
        let last = self.fields.len().saturating_sub(1);
        for (number, field) in self.fields.iter_mut().enumerate() {
            let hint = if field.name.is_empty() {
                "Answer"
            } else {
                look::label(ui, field.name);
                field.name
            };
            let edit = TextEdit::singleline(&mut field.text).password(field.is_secret);
            let response = look::edit_field(ui, hint, edit, 14);
            if number == 0 && nothing_focused && !is_entered {
                response.request_focus();
            }
            is_yes |= response.lost_focus() && is_entered && number == last;
        }
        if let Some(is_last) = &mut self.is_last {
            ui.add_space(2.0);
            look::checkbox(ui, is_last, "Don't let this page ask again");
        }
        ui.add_space(4.0);
        ui.with_layout(Layout::right_to_left(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            is_yes |= look::button(ui, Kind::Main, self.yes).clicked();
            if let Some(no) = self.no
                && look::first_stop(look::button(ui, Kind::Quiet, no)).clicked()
            {
                answer = Some(Answer::No);
            }
        });
        if ui.input(|input| input.key_pressed(Key::Escape)) {
            answer = Some(Answer::No);
        }
        if is_yes {
            answer = Some(Answer::Yes);
        }
        answer.filter(|_| ready >= 1.0)
    }
}

fn show_color(ui: &mut Ui, color: &mut Color32) -> Option<Answer> {
    ui.spacing_mut().slider_width = 240.0;
    color_picker_color32(ui, color, Alpha::Opaque);
    ui.add_space(4.0);
    let mut answer = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        if look::button(ui, Kind::Main, "Use color").clicked() {
            answer = Some(Answer::Yes);
        }
        if look::button(ui, Kind::Quiet, "Cancel").clicked() {
            answer = Some(Answer::No);
        }
    });
    ui.input(|input| {
        if input.key_pressed(Key::Escape) {
            answer = Some(Answer::No);
        } else if input.key_pressed(Key::Enter) {
            answer = Some(Answer::Yes);
        }
    });
    answer
}

pub fn new_context(is_dark: bool) -> egui::Context {
    let context = egui::Context::default();
    context.options_mut(|options| {
        options.zoom_with_keyboard = false;
        options.tessellation_options.prerasterized_discs = false;
    });
    Look::when(is_dark).apply(&context);
    context
}

/// Puts a box with `size` beside something, below it if there is room, and always inside `room`.
fn beside(place: Rect, size: Vec2, room: Rect) -> Rect {
    let size = size.min(room.size());
    let has_room_below = place.bottom() + size.y <= room.bottom();
    let is_more_above = place.top() - room.top() > room.bottom() - place.bottom();
    let top = if has_room_below || !is_more_above {
        place.bottom()
    } else {
        place.top() - size.y
    };
    let at = pos2(
        place.left().min(room.right() - size.x).max(room.left()),
        top.min(room.bottom() - size.y).max(room.top()),
    );
    Rect::from_min_size(at, size)
}

/// Works out the picture of `what` once. `room` is where the page is. `ready` goes from 0 to 1 during
/// the time that a person needs to read it, and only then it can be answered. Returns where it is, in
/// points of the window.
pub fn show(
    context: &egui::Context,
    mut input: RawInput,
    what: &mut What,
    room: Rect,
    ready: f32,
    is_still: bool,
) -> (FullOutput, Rect, Option<Answer>) {
    input.max_texture_side = Some(2048);
    context.data_mut(|data| {
        data.insert_temp(Id::NULL, IsStill(is_still));
        data.insert_temp(Id::NULL, Ready(ready));
    });
    let mut place = Rect::ZERO;
    let mut answer = None;
    let output = context.run_ui(input, |ui| {
        let look = Look::of(ui);
        let ground = ui.painter().add(Shape::Noop);
        let edge = Stroke::new(1.0, look.line);
        (place, answer) = match what {
            What::List(list) => {
                let widest = list_width(ui, list);
                let width = widest.max(list.beside.width()).clamp(120.0, 480.0);
                let size = vec2(width, list.height().min(420.0));
                let place = beside(list.beside, size, room);
                (place, list.show(ui, place, ready))
            }
            What::Question(question) => {
                let width = (room.width() - 16.0).clamp(200.0, 460.0);
                let left = room.center().x - width / 2.0;
                let top = pos2(left, room.top() - OVER_BAR);
                boxed(ui, top, width, |ui| question.show(ui, room, ready))
            }
            What::Color(color, field) => {
                let place = beside(*field, COLORS, room);
                boxed(ui, place.min, place.width(), |ui| show_color(ui, color))
            }
        };
        let shape = egui::epaint::RectShape::new(
            place,
            ROUND as u8,
            look.card,
            edge,
            StrokeKind::Inside,
        );
        ui.painter().set(ground, shape);
    });
    (output, place, answer)
}

/// Something in a box as wide as this, with room around it. Returns where the box is.
fn boxed<R>(
    ui: &mut Ui,
    top: Pos2,
    width: f32,
    contents: impl FnOnce(&mut Ui) -> R,
) -> (Rect, R) {
    let around = vec2(20.0, 16.0);
    let inside = vec2(width - 2.0 * around.x, f32::INFINITY);
    let inside = Rect::from_min_size(top + around, inside);
    let result = ui.scope_builder(UiBuilder::new().max_rect(inside), contents);
    let bottom = result.response.rect.bottom() + around.y;
    let place = Rect::from_min_max(top, pos2(top.x + width, bottom));
    (place, result.inner)
}

fn list_width(ui: &Ui, list: &List) -> f32 {
    // Measuring all would take long, and the longest text nearly always is the widest.
    let longest = list.lines.iter().map(Line::text).max_by_key(|text| text.len());
    let text = look::readable(ui, longest.unwrap_or_default()).into_owned();
    let galley = ui.painter().layout_no_wrap(text, FONT, Color32::BLACK);
    galley.size().x + 64.0
}

/// Where a short note is, which nobody can answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spot {
    /// In the middle, below the bar.
    Top,
    /// Where other browsers show the address of a link.
    Corner,
    /// Next to the pointer.
    At(Pos2),
}

/// Works out the picture of a note once. Returns where it is, in points of the window.
pub fn show_note(
    context: &egui::Context,
    mut input: RawInput,
    text: &str,
    spot: Spot,
    room: Rect,
) -> (FullOutput, Rect) {
    input.max_texture_side = Some(2048);
    let mut place = Rect::ZERO;
    let output = context.run_ui(input, |ui| {
        let look = Look::of(ui);
        let (font, width): (_, f32) = match spot {
            Spot::Top => (FontId::proportional(15.0), 600.0),
            Spot::Corner => (FontId::proportional(13.0), 700.0),
            Spot::At(_) => (FontId::proportional(13.0), 340.0),
        };
        let around = if spot == Spot::Top {
            vec2(18.0, 11.0)
        } else {
            vec2(9.0, 5.0)
        };
        let text = look::readable(ui, text).into_owned();
        let width = width.min(room.width() - 2.0 * around.x - 8.0);
        let mut job = egui::text::LayoutJob::simple(text, font, look.text, width);
        if spot == Spot::Corner {
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
        }
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
        let size = (galley.size() + 2.0 * around).ceil();
        place = match spot {
            Spot::Top => {
                let left = room.center().x - size.x / 2.0;
                Rect::from_min_size(pos2(left, room.top() + 14.0), size)
            }
            Spot::Corner => {
                Rect::from_min_size(pos2(room.left() + 6.0, room.bottom() - size.y - 6.0), size)
            }
            Spot::At(pointer) => {
                let pointer = Rect::from_min_size(pointer + vec2(8.0, -4.0), vec2(0.0, 26.0));
                beside(pointer, size, room)
            }
        };
        let edge = Stroke::new(1.0, look.line);
        ui.painter()
            .rect(place, ROUND, look.card, edge, StrokeKind::Inside);
        ui.painter().galley(place.min + around, galley, look.text);
    });
    (output, place)
}
