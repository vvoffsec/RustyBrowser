//! What appears over a page: lists, questions and short notes. This part knows nothing of the window
//! and of pages.

use egui::ecolor::Hsva;
use egui::{
    Align2, Color32, Event, FontId, FullOutput, Id, Key, Layout, Pos2, RawInput, Rect, Response,
    RichText, ScrollArea, Sense, Shape, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, Vec2,
    WidgetInfo, accesskit::Role, pos2, vec2,
};

use servo_constellation_traits::Permission;

use super::calendar::Calendar;
use crate::bar::look::{self, Icon, Kind, Look};
use crate::bar::motion::{self, IsStill, Ready};
use crate::bar::{Capture, GROUP_COLORS, Order, group_color};
use crate::dangers;
use crate::folders;
use crate::settings::{Colors, Search, Settings, ZOOMS};
use crate::shown_text;
use crate::versions::Version;

/// How round the corners are, in points.
pub const ROUND: f32 = 10.0;
/// Questions begin this far up in the bar. No page can draw there, so nothing in a page can look like
/// a question of the browser.
const OVER_BAR: f32 = 8.0;
const LINE: f32 = 30.0;
const GAP: f32 = 9.0;
const EDGE: f32 = 6.0;
const FONT: FontId = FontId::proportional(14.5);
/// How large the box with the colors is.
const COLORS: Vec2 = vec2(292.0, 320.0);
/// Letters that come one after the other this quickly, in seconds, are the start of one word.
const ONE_WORD: f64 = 1.0;

pub enum What {
    List(List),
    Question(Question),
    Color(Color),
    Date(Calendar),
    Files(Files),
    Places(Places),
    Bookmark(Bookmark),
    Name(NameForm),
    Settings(Choices),
    Start(Start),
}

/// What an empty tab shows.
#[derive(Default)]
pub struct Start {
    /// The websites that the person opens most.
    pub visited: Vec<Page>,
    pub marked: Vec<Page>,
    /// A title and a text if there is something to explain.
    pub hint: Option<[&'static str; 2]>,
    /// The first of them gets the keyboard with the next picture.
    pub gets_keyboard: bool,
}

/// One bookmark, to change it.
pub struct Bookmark {
    /// As it's kept, and as it's shown.
    pub address: String,
    pub link: String,
    pub is_new: bool,
    pub name: String,
    /// Empty if it's in none.
    pub folder: String,
    /// Those that there are.
    pub folders: Vec<String>,
    /// Why it doesn't last longer than the browser is open, if that's so.
    pub warning: Option<String>,
    pub beside: Rect,
}

/// Something with a name, to change it.
pub struct NameForm {
    pub of: Named,
    pub name: String,
    pub beside: Rect,
}

pub enum Named {
    /// A group of tabs, by its number.
    Group { number: u64, color: usize },
    /// Bookmarks, by the name so far.
    Folder(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Collection {
    History,
    Bookmarks,
    /// Those that are open. Each has its number for an address.
    Tabs,
}

/// Pages that the person was on, has marked, or has open.
pub struct Places {
    pub kind: Collection,
    /// The window keeps none.
    pub is_private: bool,
    /// Why they don't last longer than the browser is open, if that's so.
    pub warning: Option<String>,
    pub words: String,
    /// What the rows are for.
    pub state: Option<(String, [u64; 2])>,
    /// Those with these words. `count` is how many there are, also if not all are listed.
    pub rows: Vec<Page>,
    pub count: usize,
    /// The person has already asked once to forget everything, or to import bookmarks.
    pub is_sure: bool,
    /// Some came from a file, and whether the person has already asked once to remove those.
    pub has_imported: bool,
    pub removes_imported: bool,
    /// What came of the import, or of removing it.
    pub imported: Option<String>,
    /// The bookmark bar is there.
    pub has_bar: bool,
    pub beside: Rect,
}

pub struct Page {
    /// As it's kept, and as it's shown.
    pub address: String,
    pub link: String,
    pub title: String,
    pub about: String,
}

/// What the person wants with a page in a list.
#[derive(Clone, Debug, PartialEq)]
pub enum Wish {
    Open(String),
    /// In a tab behind this one.
    OpenBehind(String),
    Remove(String),
    /// Changes a bookmark.
    Edit(String),
    /// Forgets the last hour, or everything.
    ForgetHour,
    ForgetAll,
    /// Adds bookmarks from a file.
    Import,
    /// Removes all that came from one.
    RemoveImported,
}

/// What the person can choose for the browser.
pub struct Choices {
    pub now: Settings,
    /// Why they don't last longer than the browser is open, if that's so.
    pub warning: Option<String>,
    /// The registrable domain of the page in front.
    pub site: Option<String>,
    /// Whether other programs open links here. Nothing while that isn't known, or can't be changed.
    pub is_default: Option<bool>,
    pub has_vault: bool,
    pub beside: Rect,
}

/// The files that the person has saved.
pub struct Files {
    pub rows: Vec<Row>,
    /// The button that it belongs to, in points of the window.
    pub beside: Rect,
}

pub struct Row {
    pub number: u64,
    pub name: String,
    pub about: String,
    /// How much of it is there, from 0 to 1, if that's known.
    pub part: Option<f32>,
    pub is_arriving: bool,
    pub is_saved: bool,
    /// Another program would run it, so it can only be opened outside of the browser.
    pub is_program: bool,
}

/// What the person wants with a file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Deed {
    Open,
    Show,
    /// Ends it, or takes it out of the list.
    Stop,
}

/// Lets the person choose a color.
pub struct Color {
    /// This keeps the hue of a gray, which could come from any.
    color: Hsva,
    /// As the person writes it.
    text: String,
    /// What it belongs to, in points of the window.
    beside: Rect,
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
    /// What the box for that says, if it's something else.
    pub box_name: Option<&'static str>,
    /// A yes can do harm, so the Enter key alone isn't one.
    pub is_risky: bool,
    /// Where there is more about it, each with its address.
    pub links: Vec<(&'static str, &'static str)>,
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
    File(u64, Deed),
    Page(Wish),
    /// Something that the whole browser does.
    Do(Order),
}

impl What {
    /// Whether the person can write in it.
    pub fn has_fields(&self) -> bool {
        match self {
            Self::Question(question) => !question.fields.is_empty(),
            Self::Places(_) | Self::Bookmark(_) | Self::Name(_) => true,
            _ => false,
        }
    }

    /// The answer if the person goes elsewhere.
    pub fn leave(&mut self) -> Answer {
        match self {
            Self::List(list) => list.close(),
            // Nothing asks before it's lost.
            Self::Bookmark(_) | Self::Name(_) => Answer::Yes,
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
        let start = self
            .at
            .map_or(0, |at| at + usize::from(self.typed.chars().count() == 1));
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
        let far = std::mem::take(&mut self.is_far)
            .then_some(self.at)
            .flatten();
        ScrollArea::vertical()
            .auto_shrink(false)
            .show_viewport(&mut inner, |ui, _| {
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
            ScrollArea::vertical().max_height(height).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for line in self.text.lines() {
                    look::body(ui, if line.is_empty() { " " } else { line });
                }
            });
        }
        if let Some(warning) = &self.warning {
            look::note(ui, look::Tone::Warning, warning);
        }
        for (name, address) in &self.links {
            if look::link(ui, name).clicked() {
                // The question comes back with its tab.
                answer = Some(Answer::Do(Order::OpenBeside((*address).into())));
            }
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
        let mut is_yes = is_entered && self.fields.is_empty() && nothing_focused && !self.is_risky;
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
            let name = self.box_name.unwrap_or("Don't let this page ask again");
            look::checkbox(ui, is_last, name);
        }
        ui.add_space(4.0);
        ui.with_layout(Layout::right_to_left(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let kind = if self.is_risky {
                Kind::Danger
            } else {
                Kind::Main
            };
            is_yes |= look::button(ui, kind, self.yes).clicked();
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

impl Files {
    fn show(&self, ui: &mut Ui, room: Rect, ready: f32) -> Option<Answer> {
        look::title(ui, "Downloads");
        ui.add_space(4.0);
        if self.rows.is_empty() {
            look::quiet(
                ui,
                "Files that you save are listed here until you close the browser.",
            );
        }
        let mut answer = None;
        let height = (room.height() - 90.0).clamp(80.0, 420.0);
        ScrollArea::vertical().max_height(height).show(ui, |ui| {
            for (place, row) in self.rows.iter().enumerate() {
                if place > 0 {
                    look::divide(ui);
                }
                if let Some(deed) = row.show(ui) {
                    answer = Some(Answer::File(row.number, deed));
                }
            }
        });
        if ui.input(|input| input.key_pressed(Key::Escape)) {
            answer = Some(Answer::No);
        }
        answer.filter(|_| ready >= 1.0)
    }
}

impl Places {
    /// What it means for tabs is what the bar does with them.
    fn answer(&self, wish: Wish) -> Answer {
        let number = |address: &str| address.parse().unwrap_or_default();
        match wish {
            Wish::Open(tab) | Wish::OpenBehind(tab) if self.kind == Collection::Tabs => {
                Answer::Do(Order::ShowTab(number(&tab)))
            }
            Wish::Remove(tab) if self.kind == Collection::Tabs => {
                Answer::Do(Order::CloseTab(number(&tab)))
            }
            _ => Answer::Page(wish),
        }
    }

    fn show(&mut self, ui: &mut Ui, room: Rect, ready: f32) -> Option<Answer> {
        let are_marked = self.kind == Collection::Bookmarks;
        let (title, nothing) = match self.kind {
            Collection::Bookmarks => ("Bookmarks", "Mark a page with the star beside its address."),
            Collection::History => ("History", "The pages that you open will be here."),
            Collection::Tabs => ("Open tabs", ""),
        };
        let nothing = if self.is_private {
            "There are none in a private window."
        } else {
            nothing
        };
        look::title(ui, title);
        ui.add_space(4.0);
        if let Some(warning) = &self.warning {
            look::note(ui, look::Tone::Warning, warning);
        }
        let edit = TextEdit::singleline(&mut self.words).hint_text("Search");
        let field = look::edit_field(ui, "Search", edit, 14);
        // A link has the keyboard otherwise.
        let is_entered = field.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
        if ui.memory(|memory| memory.focused().is_none()) {
            field.request_focus();
        }
        if self.rows.is_empty() {
            let nothing = if self.words.is_empty() {
                nothing
            } else {
                match self.kind {
                    Collection::Tabs => "No tab has these words.",
                    _ => "No page has these words.",
                }
            };
            look::quiet(ui, nothing);
        }
        let mut answer = None;
        let more = [self.imported.is_some(), self.has_imported];
        let more = more.into_iter().filter(|is_there| *is_there).count() as f32 * 34.0;
        let height = (room.height() - 210.0 - more).clamp(80.0, 460.0);
        ScrollArea::vertical().max_height(height).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for page in &self.rows {
                if let Some(wish) = page.show(ui, self.kind) {
                    answer = Some(self.answer(wish));
                }
            }
            if self.count > self.rows.len() {
                ui.add_space(6.0);
                let text = format!(
                    "{} more. Type a word to find them.",
                    self.count - self.rows.len()
                );
                look::quiet(ui, &text);
            }
        });
        if are_marked && !self.is_private {
            ui.add_space(4.0);
            if let Some(imported) = &self.imported {
                look::small(ui, imported);
            }
            if !self.is_sure {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 20.0;
                    self.is_sure = look::link(ui, "Import from another browser").clicked();
                    let turn = if self.has_bar { "Hide" } else { "Show" };
                    if look::link(ui, &format!("{turn} the bookmark bar")).clicked() {
                        answer = Some(Answer::Do(Order::SwitchMarks));
                    }
                });
                if self.has_imported {
                    let remove = if self.removes_imported {
                        "Click again to remove all that came from a file"
                    } else {
                        "Remove imported bookmarks"
                    };
                    if look::link(ui, remove).clicked() {
                        if self.removes_imported {
                            answer = Some(Answer::Page(Wish::RemoveImported));
                        }
                        self.removes_imported = !self.removes_imported;
                    }
                }
            } else {
                look::small(
                    ui,
                    "Export the bookmarks there first. Most browsers have that in the menu of their \
                     bookmark manager.",
                );
                if look::link(ui, "Choose the exported file").clicked() {
                    self.is_sure = false;
                    self.imported = None;
                    answer = Some(Answer::Page(Wish::Import));
                }
            }
        } else if self.kind == Collection::History && !self.rows.is_empty() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 20.0;
                if look::link(ui, "Forget the last hour").clicked() {
                    answer = Some(Answer::Page(Wish::ForgetHour));
                }
                let all = if self.is_sure {
                    "Click again to forget everything"
                } else {
                    "Forget everything"
                };
                if look::link(ui, all).clicked() {
                    if self.is_sure {
                        answer = Some(Answer::Page(Wish::ForgetAll));
                    }
                    self.is_sure = !self.is_sure;
                }
            });
        }
        if ui.input(|input| input.key_pressed(Key::Escape)) {
            answer = Some(Answer::No);
        } else if is_entered
            && let [page, rest @ ..] = &*self.rows
            && (rest.is_empty() || self.kind == Collection::Tabs)
        {
            answer = Some(self.answer(Wish::Open(page.address.clone())));
        }
        answer.filter(|_| ready >= 1.0)
    }
}

impl Bookmark {
    fn show(&mut self, ui: &mut Ui, ready: f32) -> Option<Answer> {
        const MOST: usize = 8;
        let title = if self.is_new {
            "Bookmark added"
        } else {
            "Edit bookmark"
        };
        look::title(ui, title);
        look::small(ui, &self.link);
        ui.add_space(4.0);
        if let Some(warning) = &self.warning {
            look::note(ui, look::Tone::Warning, warning);
        }
        let name = look::text_field(ui, "Name", &mut self.name, &self.link);
        if ui.memory(|memory| memory.focused().is_none()) {
            name.request_focus();
        }
        look::text_field(ui, "Folder", &mut self.folder, "No folder");
        let folder = folders::name(&self.folder);
        let is_one = folder.is_empty() || self.folders.contains(&folder);
        let start = folder.to_lowercase();
        // While the person writes the name of one, only those that they may mean.
        let fitting = |(_, name): &(usize, &String)| is_one || name.to_lowercase().contains(&start);
        let all = self.folders.iter().enumerate().filter(fitting).take(MOST);
        let width = ui.available_width() - 20.0;
        let all = all.map(|(place, name)| (Some(place), shorten(ui, name.clone(), width)));
        let all: Vec<_> = all.collect();
        let mut all: Vec<_> = all.iter().map(|(place, name)| (*place, &**name)).collect();
        if !all.is_empty() {
            all.insert(0, (None, "No folder"));
            let at = self.folders.iter().position(|name| *name == folder);
            // One that isn't there yet is none of these.
            let last = at.or((!folder.is_empty()).then_some(usize::MAX));
            let mut chosen = last;
            look::choice(ui, &mut chosen, &all);
            if chosen != last {
                self.folder = chosen.map_or(String::new(), |place| self.folders[place].clone());
            }
        }
        ui.add_space(6.0);
        let mut answer = None;
        ui.with_layout(Layout::right_to_left(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if look::button(ui, Kind::Main, "Done").clicked() {
                answer = Some(Answer::Yes);
            }
            if look::button(ui, Kind::Quiet, "Remove").clicked() {
                answer = Some(Answer::Do(Order::RemoveMark(self.address.clone())));
            }
        });
        ui.input(|input| {
            if input.key_pressed(Key::Escape) {
                answer = Some(Answer::No);
            } else if input.key_pressed(Key::Enter) && answer.is_none() {
                answer = Some(Answer::Yes);
            }
        });
        answer.filter(|_| ready >= 1.0)
    }
}

impl NameForm {
    fn show(&mut self, ui: &mut Ui, ready: f32) -> Option<Answer> {
        let (title, hint) = match &self.of {
            Named::Group { .. } => ("Tab group", "No name"),
            Named::Folder(last) => ("Bookmark folder", &**last),
        };
        look::title(ui, title);
        let name = look::text_field(ui, "Name", &mut self.name, hint);
        if ui.memory(|memory| memory.focused().is_none()) {
            name.request_focus();
        }
        if let Named::Group { color: chosen, .. } = &mut self.of {
            look::label(ui, "Color");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (color, (name, _)) in GROUP_COLORS.into_iter().enumerate() {
                    let (rect, dot) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
                    let ink = group_color(ui, color);
                    let is_chosen = color == *chosen;
                    let grown = f32::from(u8::from(dot.hovered()));
                    let grown = motion::follow(ui, dot.id, grown, motion::HOVER);
                    ui.painter().circle_filled(rect.center(), 8.0 + grown, ink);
                    if is_chosen {
                        let ring = Stroke::new(2.0, ink);
                        ui.painter().circle_stroke(rect.center(), 12.5, ring);
                    }
                    look::focus_ring(ui, rect, &dot, 9);
                    dot.widget_info(|| {
                        WidgetInfo::selected(Role::RadioButton, true, is_chosen, name)
                    });
                    if dot.clicked() {
                        *chosen = color;
                    }
                }
            });
        }
        ui.add_space(6.0);
        let mut answer = None;
        ui.with_layout(Layout::right_to_left(egui::Align::Min), |ui| {
            if look::button(ui, Kind::Main, "Done").clicked() {
                answer = Some(Answer::Yes);
            }
        });
        ui.input(|input| {
            if input.key_pressed(Key::Escape) {
                answer = Some(Answer::No);
            } else if input.key_pressed(Key::Enter) && answer.is_none() {
                answer = Some(Answer::Yes);
            }
        });
        answer.filter(|_| ready >= 1.0)
    }
}

impl Choices {
    fn show(&mut self, ui: &mut Ui, room: Rect, ready: f32) -> Option<Answer> {
        look::title(ui, "Settings");
        ui.add_space(4.0);
        let before = self.now.clone();
        let mut order = None;
        let height = (room.height() - 90.0).clamp(80.0, 560.0);
        ScrollArea::vertical().max_height(height).show(ui, |ui| {
            let now = &mut self.now;
            let part = |ui: &mut Ui, name| {
                ui.add_space(8.0);
                look::label(ui, name);
            };
            if let Some(warning) = &self.warning {
                look::note(ui, look::Tone::Warning, warning);
            }
            look::label(ui, "Colors of the browser, and of websites that offer both");
            look::choice(ui, &mut now.colors, &Colors::ALL);
            part(ui, "Size of pages");
            look::choice(ui, &mut now.zoom, &ZOOMS);
            part(ui, "Search with");
            look::choice(ui, &mut now.search, &Search::ALL);
            part(ui, "At the start, show");
            let starts = [(false, "An empty tab"), (true, "The tabs from last time")];
            look::choice(ui, &mut now.brings_tabs_back, &starts);
            look::divide(ui);

            look::checkbox(ui, &mut now.shows_bookmarks, "Show the bookmark bar");
            let text = "Show the websites that you open most in new tabs";
            if look::checkbox(ui, &mut now.shows_most_visited, text).clicked() {
                now.not_at_start.clear();
            }
            if !now.not_at_start.is_empty() {
                let text = "Switch this off and on again to bring back those that you removed there.";
                look::small(ui, text);
            }
            look::divide(ui);

            look::checkbox(ui, &mut now.keeps_history, "Remember the pages that you open");
            look::small(
                ui,
                "For 90 days, encrypted on this computer. Without this, only the tabs from last time \
                 are remembered.",
            );
            if look::link(ui, "Show history").clicked() {
                order = Some(Order::ShowHistory);
            }
            look::divide(ui);

            look::checkbox(
                ui,
                &mut now.checks_spelling,
                "Underline words that are written wrong",
            );
            look::small(
                ui,
                "In English. This happens on your computer, and what you write isn't sent anywhere. A \
                 right-click on such a word shows suggestions.",
            );
            if !now.own_words.is_empty() {
                look::label(ui, "Your dictionary");
                let mut removed = None;
                for word in &now.own_words {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 20.0;
                        look::plain(ui, word);
                        let remove = ui.push_id(("word", word), |ui| look::link(ui, "Remove"));
                        if remove.inner.clicked() {
                            removed = Some(word.clone());
                        }
                    });
                }
                if let Some(word) = removed {
                    now.own_words.remove(&word);
                }
            }
            look::divide(ui);

            look::label(ui, "Websites that can show ads and trackers");
            if now.with_ads.is_empty() {
                look::small(
                    ui,
                    "None. To allow them, click on the shield beside an address.",
                );
            }
            let mut blocked = None;
            for site in &now.with_ads {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 20.0;
                    look::plain(ui, site);
                    let block = ui.push_id(site, |ui| look::link(ui, "Block again"));
                    if block.inner.clicked() {
                        blocked = Some(site.clone());
                    }
                });
            }
            if let Some(site) = blocked {
                now.with_ads.remove(&site);
            }
            look::divide(ui);

            if dangers::is_there() {
                look::checkbox(ui, &mut now.warns, "Warn about dangerous websites");
                look::small(
                    ui,
                    "The browser compares addresses with lists from Google on this computer. Only \
                     when one seems to match, Google gets a short piece of a code for it, and never \
                     the address itself. Google doesn't know every dangerous website, and can be \
                     wrong about others.",
                );
                look::divide(ui);
            }

            let permissions = now.permissions();
            if !permissions.is_empty() {
                look::label(ui, "What websites may do");
                let mut open = None;
                for (what, is_allowed) in &permissions {
                    let (origin, permission) = what;
                    let name = match permission {
                        Permission::Location => "location",
                        Permission::Notifications => "notifications",
                        Permission::Camera => "camera",
                        Permission::Microphone => "microphone",
                    };
                    let answer = if *is_allowed { "allowed" } else { "blocked" };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 20.0;
                        look::plain(ui, &shown_text::clean(origin, 60));
                        look::small(ui, &format!("{name} {answer}"));
                        let ask = ui.push_id((origin, name), |ui| look::link(ui, "Ask again"));
                        if ask.inner.clicked() {
                            open = Some(what);
                        }
                    });
                }
                if let Some(what) = open {
                    now.allowed.remove(what);
                    now.refused.remove(what);
                }
                look::divide(ui);
            }

            #[cfg(target_os = "linux")]
            if rustybrowser_media::openh264::IS_THERE {
                look::checkbox(ui, &mut now.openh264, "Play MP4 videos with H.264");
                look::small(
                    ui,
                    "OpenH264 Video Codec provided by Cisco Systems, Inc. The browser gets it from \
                     Cisco when a website first needs it. A change counts for tabs that you open \
                     after it.",
                );
                if look::link(ui, "License of OpenH264").clicked() {
                    let license = concat!(
                        env!("CARGO_PKG_REPOSITORY"),
                        "/blob/main/media/openh264-license.txt"
                    );
                    order = Some(Order::Open(license.into()));
                }
                look::divide(ui);
            }

            look::label(ui, "Cookies and other data of websites");
            if let Some(site) = &self.site
                && look::link(ui, &format!("Delete the data of {}", shown_text::clean(site, 40))).clicked()
            {
                order = Some(Order::ForgetData);
            }
            if look::link(ui, "Delete the data of all websites").clicked() {
                order = Some(Order::ForgetAllData);
            }
            look::divide(ui);

            // Down here, because it can come a moment after the rest.
            if self.is_default == Some(false)
                && look::link(ui, "Make RustyBrowser your default browser").clicked()
            {
                order = Some(Order::BecomeDefault);
            }
            if self.has_vault && look::link(ui, "Passwords and saved sign-ins").clicked() {
                order = Some(Order::ShowVault);
            }
            if look::link(ui, "Source code and licenses").clicked() {
                order = Some(Order::Open(env!("CARGO_PKG_REPOSITORY").into()));
            }
            let version = format!("RustyBrowser {}", Version::own());
            let version = match self.is_default {
                Some(true) => version + ", your default browser",
                _ => version,
            };
            look::small(ui, &version);
        });
        if ui.input(|input| input.key_pressed(Key::Escape)) {
            return Some(Answer::No);
        }
        if ready < 1.0 {
            self.now = before;
            return None;
        }
        if self.now != before {
            order = Some(Order::Set(self.now.clone()));
        }
        order.map(Answer::Do)
    }
}

impl Page {
    /// A bookmark can be changed too.
    fn show(&self, ui: &mut Ui, kind: Collection) -> Option<Wish> {
        let is_marked = kind == Collection::Bookmarks;
        let look = Look::of(ui);
        let size = vec2(ui.available_width(), 50.0);
        let id = Id::unique(("page", &self.address));
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        if !ui.is_rect_visible(rect) {
            return None;
        }
        let response = ui.interact(rect, id, Sense::click());
        let hovered = f32::from(u8::from(response.contains_pointer()));
        let hovered = motion::follow(ui, id, hovered, motion::HOVER);
        let plate = rect.expand2(vec2(8.0, 0.0));
        let ground = look.quiet_hovered.gamma_multiply(hovered);
        ui.painter().rect_filled(plate, 7, ground);
        look::focus_ring(ui, plate.shrink(2.0), &response, 5);

        let inside = rect.with_max_x(rect.right() - if is_marked { 62.0 } else { 34.0 });
        let title = if self.title.is_empty() {
            fit_link(ui, &self.link, FONT, inside.width())
        } else {
            let title = look::readable(ui, &self.title).into_owned();
            shorten(ui, title, inside.width())
        };
        let painter = ui.painter_at(inside);
        painter.text(
            inside.min + vec2(0.0, 7.0),
            Align2::LEFT_TOP,
            title,
            FONT,
            look.text,
        );
        let small = FontId::proportional(12.5);
        let about = painter.layout_no_wrap(self.about.clone(), small.clone(), look.muted);
        let low = inside.top() + 28.0;
        let link = inside.with_max_x(inside.right() - about.size().x - 12.0);
        painter.galley(pos2(link.right() + 12.0, low), about, look.muted);
        let painter = ui.painter_at(link);
        painter.text(
            pos2(link.left(), low),
            Align2::LEFT_TOP,
            fit_link(ui, &self.link, small.clone(), link.width()),
            small,
            look.muted,
        );

        let name = format!("{}, {}, {}", self.title, self.link, self.about);
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Link, true, &name));
        let is_pressed = |what: &str, away: f32, lines: Lines| {
            let center = pos2(rect.right() - away, rect.center().y);
            sign(
                ui,
                center,
                id.with(what),
                hovered,
                [what, &self.link],
                lines,
            )
        };
        let pencil: [&[_]; 2] = [
            &[
                [-5.0, 5.0],
                [-4.0, 1.5],
                [3.0, -5.5],
                [5.5, -3.0],
                [-1.5, 4.0],
                [-5.0, 5.0],
            ],
            &[[1.0, -3.5], [3.5, -1.0]],
        ];
        let edits = is_marked && is_pressed("Edit", 40.0, &pencil);
        let removes = is_pressed(
            if kind == Collection::Tabs {
                "Close"
            } else {
                "Remove"
            },
            12.0,
            CROSS,
        );
        if edits {
            Some(Wish::Edit(self.address.clone()))
        } else if removes {
            Some(Wish::Remove(self.address.clone()))
        } else {
            self.opened(ui, &response)
        }
    }

    /// What comes of a click on it.
    fn opened(&self, ui: &Ui, response: &Response) -> Option<Wish> {
        let behind = ui.input(|input| input.modifiers.command);
        if response.middle_clicked() || response.clicked() && behind {
            Some(Wish::OpenBehind(self.address.clone()))
        } else {
            response.clicked().then(|| Wish::Open(self.address.clone()))
        }
    }

    /// One of the websites in an empty tab.
    fn show_tile(&self, ui: &mut Ui, rect: Rect, is_first: bool, can_go: bool) -> Option<Wish> {
        let look = Look::of(ui);
        let id = Id::unique(("tile", can_go, &self.address));
        let response = ui.interact(rect, id, Sense::click());
        if is_first {
            response.request_focus();
        }
        let hovered = f32::from(u8::from(response.contains_pointer()));
        let hovered = motion::follow(ui, id, hovered, motion::HOVER);
        let ground = look.card.lerp_to_gamma(look.quiet_hovered, hovered);
        ui.painter().rect_filled(rect, ROUND, ground);
        let edge = Stroke::new(1.0, look.line);
        ui.painter()
            .rect_stroke(rect, ROUND, edge, StrokeKind::Inside);
        look::focus_ring(ui, rect, &response, ROUND as u8);
        let name = (self.link.split_once("://")).map_or(&*self.link, |(_, name)| name);
        look::letter_mark(ui, rect.left_center() + vec2(30.0, 0.0), 34.0, name);
        let inside = rect.with_max_x(rect.right() - if can_go { 14.0 } else { 0.0 });
        // A little less than there is, because this one adds up the letters.
        let room = inside.width() - 58.0 - 13.0;
        let link = fit_link(ui, &self.link, FontId::proportional(13.0), room);
        let title = if self.title.is_empty() {
            fit_link(ui, &self.link, look::strong(14.5), room)
        } else {
            self.title.clone()
        };
        look::two_lines(ui, inside, 58.0, &title, &link);
        let name = format!("{}, {}", self.title, self.link);
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Link, true, &name));
        let corner = rect.right_top() + vec2(-15.0, 15.0);
        let names = ["Remove", &self.link];
        if can_go && sign(ui, corner, id.with("Remove"), hovered, names, CROSS) {
            return Some(Wish::Remove(self.address.clone()));
        }
        self.opened(ui, &response)
    }
}

type Lines<'a> = &'a [&'a [[f32; 2]]];

const CROSS: Lines = &[&[[-4.0, -4.0], [4.0, 4.0]], &[[-4.0, 4.0], [4.0, -4.0]]];

/// A small sign that comes with the mouse or the keyboard. Returns whether it was pressed. `names` are
/// what it does, and to what.
fn sign(ui: &Ui, center: Pos2, id: Id, hovered: f32, names: [&str; 2], lines: Lines) -> bool {
    let look = Look::of(ui);
    let place = Rect::from_center_size(center, vec2(26.0, 26.0));
    let button = ui.interact(place, id, Sense::click());
    button.widget_info(|| {
        let name = names.join(" ");
        egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, name)
    });
    let ink = if button.has_focus() {
        look.text
    } else if button.contains_pointer() {
        look.text.gamma_multiply(hovered)
    } else {
        look.muted.gamma_multiply(hovered)
    };
    for line in lines {
        let line = line.iter().map(|[x, y]| center + vec2(*x, *y));
        ui.painter().line(line.collect(), Stroke::new(1.5, ink));
    }
    look::focus_ring(ui, place, &button, 5);
    button.clicked()
}

impl Start {
    /// Shows as much as there is room for. Returns where it is.
    fn show(&mut self, ui: &mut Ui, room: Rect, ready: f32) -> (Rect, Option<Answer>) {
        const TILE: f32 = 62.0;
        const HEADING: f32 = 34.0;
        const BETWEEN: f32 = 10.0;
        /// Around it, for the ring that shows where the keyboard is.
        const AROUND: f32 = 4.0;
        let look = Look::of(ui);
        let width = (room.width() - 48.0).clamp(160.0, 880.0);
        let top = room.top() + (room.height() * 0.1).clamp(12.0, 64.0);
        let left = room.center().x - width / 2.0;
        let all = Rect::from_min_size(pos2(left, top), vec2(width, 0.0));
        if let Some([title, text]) = self.hint {
            let narrow = Rect::from_center_size(all.center(), vec2(width.min(480.0), 0.0));
            let (place, ()) = boxed(ui, narrow.min, narrow.width(), |ui| {
                look::title(ui, title);
                look::body(ui, text);
            });
            return (place, None);
        }
        let columns = ((width + BETWEEN) / 200.0).floor().clamp(1.0, 4.0);
        let wide = (width + BETWEEN) / columns - BETWEEN;
        let (mut wish, mut down) = (None, top);
        let mut is_first = std::mem::take(&mut self.gets_keyboard);
        let parts = [
            ("Websites you open most", &self.visited, true),
            ("Bookmarks", &self.marked, false),
        ];
        for (name, pages, can_go) in parts {
            if pages.is_empty() || down + HEADING + TILE > room.bottom() {
                continue;
            }
            let at = pos2(left, down);
            ui.painter()
                .text(at, Align2::LEFT_TOP, name, look::strong(15.0), look.text);
            down += HEADING;
            for row in pages.chunks(columns as usize) {
                if down + TILE > room.bottom() {
                    break;
                }
                for (column, page) in row.iter().enumerate() {
                    let at = pos2(left + column as f32 * (wide + BETWEEN), down);
                    let rect = Rect::from_min_size(at, vec2(wide, TILE));
                    let is_first = std::mem::take(&mut is_first);
                    wish = page.show_tile(ui, rect, is_first, can_go).or(wish);
                }
                down += TILE + BETWEEN;
            }
            down += 22.0;
        }
        let place = all.with_max_y(down.max(top + 1.0)).expand(AROUND);
        let answer = wish.map(Answer::Page).filter(|_| ready >= 1.0);
        (place.intersect(room), answer)
    }
}

impl Row {
    fn show(&self, ui: &mut Ui) -> Option<Deed> {
        let look = Look::of(ui);
        let name = look::readable(ui, &self.name).into_owned();
        // The middle of a long name matters least, because its end says what kind of file it is.
        let name = shorten(ui, name, ui.available_width());
        ui.label(RichText::new(name).font(FONT).color(look.text));
        look::small(ui, &self.about);
        if let Some(part) = self.part.filter(|_| self.is_arriving) {
            let id = Id::unique(("file", self.number));
            let part = motion::follow(ui, id, part, motion::CHANGE);
            let size = vec2(ui.available_width(), 4.0);
            let (line, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(line, 2, look.quiet_hovered);
            let done = Rect::from_min_size(line.min, vec2(size.x * part, size.y));
            ui.painter().rect_filled(done, 2, look.accent);
        }
        let mut deed = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 20.0;
            let mut offer = |ui: &mut Ui, text, wanted| {
                let id = (text, self.number);
                if ui.push_id(id, |ui| look::link(ui, text)).inner.clicked() {
                    deed = Some(wanted);
                }
            };
            if self.is_saved {
                if !self.is_program {
                    offer(ui, "Open", Deed::Open);
                }
                offer(ui, "Show in folder", Deed::Show);
            }
            if self.is_arriving {
                offer(ui, "Stop", Deed::Stop);
            } else {
                offer(ui, "Remove from list", Deed::Stop);
            }
        });
        deed
    }
}

fn fits(ui: &Ui, text: &str, font: FontId, width: f32) -> bool {
    let galley = (ui.painter()).layout_no_wrap(text.to_owned(), font, Color32::BLACK);
    galley.size().x <= width
}

fn fit_link(ui: &Ui, link: &str, font: FontId, width: f32) -> String {
    shown_text::fit_link(link, |text| fits(ui, text, font.clone(), width))
}

/// Takes letters out of the middle until it fits.
fn shorten(ui: &Ui, text: String, width: f32) -> String {
    let fits = |text: &str| fits(ui, text, FONT, width);
    if fits(&text) {
        return text;
    }
    let letters: Vec<_> = text.chars().collect();
    let cut = |kept: usize| {
        let end = kept.min(12);
        let start = letters[..kept - end].iter();
        let end = letters[letters.len() - end..].iter();
        start.chain(['…'].iter()).chain(end).collect::<String>()
    };
    let (mut fitting, mut too_long) = (0, letters.len());
    while fitting + 1 < too_long {
        let kept = fitting.midpoint(too_long);
        if fits(&cut(kept)) {
            fitting = kept;
        } else {
            too_long = kept;
        }
    }
    cut(fitting)
}

impl Color {
    pub fn new(color: Color32, beside: Rect) -> Self {
        Self {
            color: color.into(),
            text: hex(color),
            beside,
        }
    }

    pub fn chosen(&self) -> Color32 {
        self.color.into()
    }

    /// A field with all shades of one hue, a strip with all hues, and the color in writing.
    fn show(&mut self, ui: &mut Ui, ready: f32) -> Option<Answer> {
        let id = Id::unique("shades");
        let width = ui.available_width();
        let (field, shades) = ui.allocate_exact_size(vec2(width, 150.0), Sense::hover());
        ui.add_space(4.0);
        let (strip, hues) = ui.allocate_exact_size(vec2(width, 18.0), Sense::hover());
        let grab = |response: egui::Response, id: Id| {
            let response = ui.interact(response.rect, id, Sense::click_and_drag());
            let at = response.interact_pointer_pos()?;
            let part = (at - response.rect.min) / response.rect.size();
            Some(part.clamp(Vec2::ZERO, Vec2::splat(1.0)))
        };
        let last = self.color;
        if let Some(at) = grab(shades, id) {
            (self.color.s, self.color.v) = (at.x, 1.0 - at.y);
        }
        if let Some(at) = grab(hues, id.with("hues")) {
            // The end of the strip is the same red as its start.
            self.color.h = at.x.min(0.999);
        }
        if self.color != last {
            self.text = hex(self.chosen());
        }

        let painter = ui.painter();
        let hue = self.color.h;
        paint_colors(painter, field, [32, 18], |x, y| {
            Hsva::new(hue, x, 1.0 - y, 1.0)
        });
        paint_colors(painter, strip, [64, 1], |x, _| Hsva::new(x, 1.0, 1.0, 1.0));
        let part = vec2(self.color.s, 1.0 - self.color.v);
        let knob = field.min + part * field.size();
        let ring = |at, color, radius| {
            painter.circle_stroke(at, radius, Stroke::new(2.0, color));
        };
        for at in [
            knob,
            pos2(strip.left() + hue * strip.width(), strip.center().y),
        ] {
            ring(at, Color32::BLACK, 8.0);
            ring(at, Color32::WHITE, 6.0);
        }

        ui.add_space(6.0);
        let edit = TextEdit::singleline(&mut self.text);
        let written = look::edit_field(ui, "Color in writing, such as #ff8800", edit, 14);
        if written.changed()
            && let Some(color) = from_hex(&self.text)
        {
            self.color = color.into();
        }
        ui.add_space(4.0);
        let mut answer = None;
        ui.with_layout(Layout::right_to_left(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if look::button(ui, Kind::Main, "Use color").clicked() {
                answer = Some(Answer::Yes);
            }
            if look::button(ui, Kind::Quiet, "Cancel").clicked() {
                answer = Some(Answer::No);
            }
            // As large as the button beside it, in the color that is chosen.
            let (swatch, _) = ui.allocate_exact_size(vec2(44.0, 36.0), Sense::hover());
            ui.painter().rect_filled(swatch, 7, self.chosen());
        });
        ui.input(|input| {
            if input.key_pressed(Key::Escape) {
                answer = Some(Answer::No);
            } else if input.key_pressed(Key::Enter) && answer.is_none() {
                answer = Some(Answer::Yes);
            }
        });
        answer.filter(|_| ready >= 1.0)
    }
}

fn hex(color: Color32) -> String {
    let [red, green, blue, _] = color.to_array();
    format!("#{red:02x}{green:02x}{blue:02x}")
}

fn from_hex(text: &str) -> Option<Color32> {
    let digits = text.trim().trim_start_matches('#');
    let is_hex = digits.len() == 6 && digits.bytes().all(|digit| digit.is_ascii_hexdigit());
    let number = u32::from_str_radix(digits, 16).ok().filter(|_| is_hex)?;
    let [_, red, green, blue] = number.to_be_bytes();
    Some(Color32::from_rgb(red, green, blue))
}

/// Fills `rect` with so many steps of what `color` says for each place in it, from 0 to 1.
fn paint_colors(
    painter: &egui::Painter,
    rect: Rect,
    steps: [u16; 2],
    color: impl Fn(f32, f32) -> Hsva,
) {
    let [columns, rows] = steps.map(f32::from);
    let mut mesh = egui::Mesh::default();
    for row in 0..=steps[1] {
        for column in 0..=steps[0] {
            let (x, y) = (f32::from(column) / columns, f32::from(row) / rows);
            let at = rect.min + vec2(x, y) * rect.size();
            mesh.colored_vertex(at, color(x, y).into());
        }
    }
    let wide = u32::from(steps[0]) + 1;
    for row in 0..u32::from(steps[1]) {
        for column in 0..u32::from(steps[0]) {
            let at = row * wide + column;
            mesh.add_triangle(at, at + 1, at + wide);
            mesh.add_triangle(at + 1, at + wide, at + wide + 1);
        }
    }
    painter.add(mesh);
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
            What::Color(color) => {
                let place = beside(color.beside, COLORS, room);
                boxed(ui, place.min, place.width(), |ui| color.show(ui, ready))
            }
            What::Date(calendar) => {
                let place = beside(calendar.beside, calendar.size(), room);
                boxed(ui, place.min, place.width(), |ui| calendar.show(ui, ready))
            }
            What::Files(files) => {
                let width = (room.width() - 16.0).clamp(200.0, 380.0);
                let left = (files.beside.right() - width).max(room.left() + 8.0);
                let top = pos2(left, files.beside.bottom());
                boxed(ui, top, width, |ui| files.show(ui, room, ready))
            }
            What::Places(places) => {
                let width = (room.width() - 16.0).clamp(200.0, 560.0);
                let left = (places.beside.right() - width).max(room.left() + 8.0);
                let top = pos2(left, places.beside.bottom());
                boxed(ui, top, width, |ui| places.show(ui, room, ready))
            }
            What::Bookmark(bookmark) => {
                let width = (room.width() - 16.0).clamp(200.0, 380.0);
                let left = (bookmark.beside.right() - width).max(room.left() + 8.0);
                let top = pos2(left, bookmark.beside.bottom());
                boxed(ui, top, width, |ui| bookmark.show(ui, ready))
            }
            What::Name(form) => {
                let width = (room.width() - 16.0).clamp(200.0, 310.0);
                let left = form.beside.left().min(room.right() - 8.0 - width);
                let top = pos2(left.max(room.left() + 8.0), form.beside.bottom());
                boxed(ui, top, width, |ui| form.show(ui, ready))
            }
            What::Settings(choices) => {
                let width = (room.width() - 16.0).clamp(200.0, 460.0);
                let left = (choices.beside.right() - width).max(room.left() + 8.0);
                let top = pos2(left, choices.beside.bottom());
                boxed(ui, top, width, |ui| choices.show(ui, room, ready))
            }
            What::Start(start) => {
                (place, answer) = start.show(ui, room, ready);
                // There's nothing below it that it has to stand out from.
                let shape = Shape::rect_filled(place, 0, look.page);
                ui.painter().set(ground, shape);
                return;
            }
        };
        let shape =
            egui::epaint::RectShape::new(place, ROUND as u8, look.card, edge, StrokeKind::Inside);
        ui.painter().set(ground, shape);
    });
    (output, place, answer)
}

/// Something in a box as wide as this, with room around it. Returns where the box is.
fn boxed<R>(ui: &mut Ui, top: Pos2, width: f32, contents: impl FnOnce(&mut Ui) -> R) -> (Rect, R) {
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
    let longest = list
        .lines
        .iter()
        .map(Line::text)
        .max_by_key(|text| text.len());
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
    /// Above on the right, with this sign in place of a text.
    Sign(Capture),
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
            Spot::At(_) | Spot::Sign(_) => (FontId::proportional(13.0), 340.0),
        };
        let around = if spot == Spot::Top {
            vec2(18.0, 11.0)
        } else {
            vec2(9.0, 5.0)
        };
        let text = look::readable(ui, text).into_owned();
        let width = width.min(room.width() - 2.0 * around.x - 8.0);
        let text = if spot == Spot::Corner {
            fit_link(ui, &text, font.clone(), width)
        } else {
            text
        };
        let mut job = egui::text::LayoutJob::simple(text, font, look.text, width);
        if spot == Spot::Corner {
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
        }
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
        let size = match spot {
            Spot::Sign(_) => vec2(30.0, 30.0),
            _ => (galley.size() + 2.0 * around).ceil(),
        };
        place = match spot {
            Spot::Sign(_) => {
                Rect::from_min_size(pos2(room.right() - size.x - 10.0, room.top() + 10.0), size)
            }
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
        if let Spot::Sign(capture) = spot {
            capture.sign(ui.painter(), place.center(), look.danger);
        }
        ui.painter().galley(place.min + around, galley, look.text);
    });
    (output, place)
}
