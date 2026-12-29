//! Where the person types something secret.
//!
//! egui's own text fields keep copies of the text and an undo history, so secrets never go there.
//! They come here straight from the keyboard, into one buffer that never moves and is wiped.
//!
//! What we can't wipe: the keyboard driver, the system's window server and an input method have
//! seen each key. winit makes a short text for each of them, whose memory is used again soon, and
//! arboard one for each paste. On X11 every other program can read all keys and the clipboard.

use std::time::Duration;

use egui::{Align2, Event, FontId, Id, Key, Rect, Sense, Ui, pos2, vec2};
use zeroize::{Zeroize, Zeroizing};

use super::look::{self, Look};
use super::motion;
use crate::secret::SecretString;

/// In bytes. More than anybody types.
pub const LONGEST: usize = 1024;
/// How long a password stays readable after the person has asked for it.
pub const SHOW_FOR: Duration = Duration::from_secs(30);
const HEIGHT: f32 = 42.0;

/// What was typed since the last time the screen was worked out, on its way to the field that has
/// the focus.
pub struct Typed {
    text: Zeroizing<String>,
    is_too_long: bool,
    /// Something came too soon or too late to be taken. In a row of pins, nobody would notice.
    pub has_missed: bool,
    /// A field for secrets has the focus, so text comes here and not to egui.
    pub is_wanted: bool,
}

impl Default for Typed {
    fn default() -> Self {
        Self {
            text: Zeroizing::new(String::with_capacity(LONGEST)),
            is_too_long: false,
            has_missed: false,
            is_wanted: false,
        }
    }
}

impl Typed {
    pub fn add(&mut self, text: &str) {
        if self.text.len() + text.len() > LONGEST {
            self.is_too_long = true;
        } else {
            self.text.push_str(text);
        }
    }

    /// Whatever nobody wanted is gone too.
    pub fn wipe(&mut self) {
        self.text.zeroize();
        self.is_too_long = false;
        self.has_missed = false;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// On one line. Shown as pins, unless the person wants to see it.
    Password,
    /// This many words of a code, each with its number. These are shown: nobody can type so many
    /// words blindly.
    Words(usize),
}

pub struct SecretField {
    text: Zeroizing<String>,
    kind: Kind,
    is_shown: bool,
    is_all_selected: bool,
    wants_focus: bool,
    /// Since when nobody has used it while it's shown, in the seconds that egui counts.
    shown_at: f64,
    /// When the last letter came.
    typed_at: Option<f64>,
    problem: Option<&'static str>,
    /// Until the person starts from the beginning.
    misses_letters: bool,
}

/// What happened in a [`SecretField`].
#[derive(Default)]
pub struct Changes {
    pub changed: bool,
    /// The person pressed Enter.
    pub entered: bool,
}

impl SecretField {
    pub fn password() -> Self {
        Self::new(Kind::Password)
    }

    pub fn words(count: usize) -> Self {
        Self::new(Kind::Words(count))
    }

    fn new(kind: Kind) -> Self {
        Self {
            // Never grows, which would leave a copy behind.
            text: Zeroizing::new(String::with_capacity(LONGEST)),
            kind,
            is_shown: kind != Kind::Password,
            is_all_selected: false,
            wants_focus: false,
            shown_at: 0.0,
            typed_at: None,
            problem: None,
            misses_letters: false,
        }
    }

    pub fn hide(&mut self) {
        if self.kind == Kind::Password {
            self.is_shown = false;
        }
    }

    /// Takes the keyboard as soon as it's on the screen.
    pub fn focus(&mut self) {
        self.wants_focus = true;
    }

    pub fn reveal(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// A copy, for the vault.
    pub fn secret(&self) -> SecretString {
        self.reveal().into()
    }

    pub fn clear(&mut self) {
        self.text.zeroize();
        self.is_all_selected = false;
        self.problem = None;
        self.misses_letters = false;
    }

    /// Replaces everything.
    pub fn set(&mut self, text: &str) {
        self.clear();
        self.add(text);
    }

    /// Adds all of `text` or nothing: a password that was cut off would be hard to notice.
    fn add(&mut self, text: &str) {
        // Copying a line often takes the line break along.
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            return;
        }
        if self.is_all_selected {
            self.clear();
        }
        self.problem = None;
        if self.text.len() + text.len() > LONGEST {
            self.problem = Some("That's too long. Nothing was added.");
        } else if self.kind == Kind::Password && text.contains(char::is_control) {
            self.problem = Some("That has line breaks or tabs in it. Nothing was added.");
        } else {
            for letter in text.chars() {
                self.text
                    .push(if letter.is_control() { ' ' } else { letter });
            }
        }
    }

    fn remove_last(&mut self, whole_word: bool) {
        self.problem = None;
        if self.is_all_selected {
            return self.clear();
        }
        if whole_word {
            let kept = self.text.trim_end().rfind(' ').map_or(0, |space| space + 1);
            self.text.truncate(kept);
        } else {
            self.text.pop();
        }
        self.misses_letters &= !self.is_empty();
        // What was removed is still there behind the end of the text. It's wiped with the rest,
        // which is soon, as with everything here.
    }

    /// Shows the field with its label. Give `typed` to every field, and only the one with the focus
    /// takes it.
    pub fn show(&mut self, ui: &mut Ui, name: &str, typed: &mut Typed) -> Changes {
        let look = Look::of(ui);
        let id = ui.make_persistent_id(name);
        let (time, is_in_front) = ui.input(|input| (input.time, input.focused));
        // Nobody reads it while another window is in front.
        if !is_in_front || time - self.shown_at >= SHOW_FOR.as_secs_f64() {
            self.hide();
        }
        ui.horizontal(|ui| {
            look::label(ui, name);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let text = if self.is_shown { "Hide" } else { "Show" };
                if look::link(ui, text)
                    .accessible_name(format!("{text}: {name}"))
                    .clicked()
                {
                    self.is_shown = !self.is_shown;
                    self.shown_at = time;
                }
            });
        });
        let rows = match self.kind {
            Kind::Password => 1,
            Kind::Words(count) => count.div_ceil(3),
        };
        let height = if rows == 1 {
            HEIGHT
        } else {
            rows as f32 * 30.0 + 16.0
        };
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let response = ui.interact(rect, id, Sense::click());
        let is_next = std::mem::take(&mut self.wants_focus);
        if response.clicked() || is_next {
            response.request_focus();
            self.is_all_selected = false;
        }
        look::keep_in_view(ui, &response);
        let has_focus = response.has_focus();
        let changes = if has_focus {
            typed.is_wanted = true;
            let mut changes = self.read(ui, id, typed);
            // That was for the field before this one.
            changes.entered &= !is_next;
            changes
        } else {
            self.is_all_selected = false;
            Changes::default()
        };
        if changes.changed {
            self.shown_at = time;
        }
        if self.is_shown && self.kind == Kind::Password {
            let left = SHOW_FOR.as_secs_f64() - (time - self.shown_at);
            ui.request_repaint_after(Duration::from_secs_f64(left.max(0.0)));
        }
        // Says what it is, and never what is in it.
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::accesskit::Role::PasswordInput, ui.is_enabled(), name)
        });

        let missing = "Some of what you typed or pasted is missing. Please start again.";
        let problem = self.problem.or(self.misses_letters.then_some(missing));
        look::field_frame(ui, rect, has_focus, problem.is_some());
        let painter = ui.painter_at(rect.shrink(2.0));
        if self.is_all_selected && !self.is_empty() {
            painter.rect_filled(rect.shrink(6.0), 4.0, look.selection);
        }
        match self.kind {
            Kind::Password => {
                let falling = 1.0 - motion::ease(motion::part_since(ui, self.typed_at, 0.18));
                self.draw_line(&painter, rect, look, has_focus, falling);
            }
            Kind::Words(count) => self.draw_words(&painter, rect, look, has_focus, count),
        }
        if let Some(problem) = problem {
            look::problem(ui, problem);
        }
        changes
    }

    /// Takes what was typed, and the keys that have a meaning here.
    fn read(&mut self, ui: &Ui, id: Id, typed: &mut Typed) -> Changes {
        // Arrows would move the focus.
        let filter = egui::EventFilter {
            horizontal_arrows: true,
            vertical_arrows: true,
            ..Default::default()
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(id, filter));
        let mut changes = Changes::default();
        if typed.is_too_long {
            self.problem = Some("That's too long. Nothing was added.");
        }
        self.misses_letters |= typed.has_missed;
        if !typed.text.is_empty() {
            self.add(&typed.text);
            self.typed_at = Some(ui.input(|input| input.time));
            changes.changed = true;
        }
        typed.wipe();
        ui.input(|input| {
            for event in &input.events {
                let Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                else {
                    continue;
                };
                match key {
                    Key::Backspace => {
                        self.remove_last(modifiers.command || modifiers.alt);
                        self.typed_at = None;
                        changes.changed = true;
                    }
                    Key::A if modifiers.command => self.is_all_selected = !self.is_empty(),
                    Key::Delete if self.is_all_selected => {
                        self.clear();
                        changes.changed = true;
                    }
                    Key::ArrowLeft | Key::ArrowRight | Key::Home | Key::End => {
                        self.is_all_selected = false;
                    }
                    Key::Enter => changes.entered = true,
                    _ => {}
                }
            }
        });
        changes
    }

    fn draw_line(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        look: &Look,
        has_focus: bool,
        falling: f32,
    ) {
        let step = if self.is_shown {
            look::secret_width(painter)
        } else {
            look::PIN
        };
        let left = rect.left() + 14.0;
        let count = if self.is_shown {
            look::secret_signs(painter, &self.text, false).count()
        } else {
            self.text.chars().count()
        };
        // The end stays visible, because that's where the next letter goes.
        let room = ((rect.width() - 32.0) / step) as usize;
        let hidden = count.saturating_sub(room);
        let at = |place: usize| pos2(left + place as f32 * step, rect.center().y);
        if self.is_shown {
            let signs = look::secret_signs(painter, &self.text, false).skip(hidden);
            for (place, sign) in signs.enumerate() {
                look::secret_sign(painter, at(place), sign, look);
            }
        } else {
            for place in 0..count - hidden {
                // The last one has just come.
                let is_last = place + hidden + 1 == count;
                let down = if is_last { falling } else { 0.0 };
                look::pin(painter, at(place) + vec2(3.0, 0.0), down, look.text);
            }
        }
        if has_focus && !self.is_all_selected {
            let end = at(count - hidden);
            caret(painter, end.x + 1.0, end.y, look);
        }
    }

    fn draw_words(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        look: &Look,
        has_focus: bool,
        count: usize,
    ) {
        let rows = count.div_ceil(3);
        let cell = |place: usize| {
            let column = (rect.width() - 24.0) / 3.0;
            let x = rect.left() + 14.0 + (place / rows) as f32 * column;
            pos2(x, rect.top() + 8.0 + ((place % rows) as f32 + 0.5) * 30.0)
        };
        if count > 1 {
            for place in 0..count {
                number(painter, cell(place), place + 1, look);
            }
        }
        let indent = if count > 1 { 30.0 } else { 0.0 };
        let step = look::secret_width(painter);
        let (mut place, mut letters) = (0, 0);
        for letter in self.text.chars() {
            // The numbers in front of the words are fine in a pasted code, and aren't shown.
            if !letter.is_alphabetic() {
                if letters > 0 {
                    (place, letters) = (place + 1, 0);
                }
                continue;
            }
            if place < count && letters < 12 {
                let at = cell(place) + vec2(indent + letters as f32 * step, 0.0);
                if self.is_shown {
                    look::secret_letter(painter, at, letter, look);
                } else {
                    look::pin(painter, at + vec2(3.0, 0.0), 0.0, look.text);
                }
            }
            letters += 1;
        }
        if has_focus && !self.is_all_selected && place < count {
            let at = cell(place) + vec2(indent + letters.min(12) as f32 * step + 1.0, 0.0);
            caret(painter, at.x, at.y, look);
        }
    }

    /// How many words there are so far.
    pub fn count_words(&self) -> usize {
        (self.text.split(|letter: char| !letter.is_alphabetic()))
            .filter(|word| !word.is_empty())
            .count()
    }
}

fn caret(painter: &egui::Painter, x: f32, y: f32, look: &Look) {
    painter.vline(x, y - 10.0..=y + 10.0, (1.5, look.accent_text));
}

pub fn number(painter: &egui::Painter, at: egui::Pos2, number: usize, look: &Look) {
    painter.text(
        at + vec2(18.0, 0.0),
        Align2::RIGHT_CENTER,
        number,
        FontId::proportional(13.0),
        look.muted,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_never_moves() {
        let mut field = SecretField::password();
        let start = field.text.as_ptr();
        for _ in 0..3 {
            for letter in ["a", "é", "漢", "correct horse", "\u{1f600}"] {
                field.add(letter);
            }
            field.remove_last(false);
            assert_eq!(field.reveal(), "aé漢correct horse");
            field.remove_last(true);
            assert_eq!(field.reveal(), "aé漢correct ");
            field.is_all_selected = true;
            field.add("new");
            assert_eq!(field.reveal(), "new");
            field.set(&"x".repeat(LONGEST));
            assert_eq!(field.text.len(), LONGEST);
            field.is_all_selected = true;
            field.remove_last(false);
            assert!(field.is_empty() && !field.is_all_selected);
            assert_eq!(field.text.as_ptr(), start);
            assert_eq!(field.text.capacity(), LONGEST);
        }
        let mut typed = Typed::default();
        let start = typed.text.as_ptr();
        for _ in 0..3 {
            typed.add(&"x".repeat(LONGEST));
            assert!(!typed.is_too_long);
            typed.add("x");
            assert!(typed.is_too_long);
            typed.wipe();
            assert!(typed.text.is_empty() && !typed.is_too_long);
        }
        assert_eq!(typed.text.as_ptr(), start);
    }

    #[test]
    fn adds_everything_or_nothing() {
        let mut field = SecretField::password();
        field.add(&"x".repeat(LONGEST - 1));
        field.add("é");
        assert_eq!(field.text.len(), LONGEST - 1);
        assert!(field.problem.is_some());
        field.add("y");
        assert_eq!(field.text.len(), LONGEST);
        assert!(field.problem.is_none());

        field.set("from a line\r\n");
        assert_eq!(field.reveal(), "from a line");
        field.set("two\nlines");
        assert!(field.is_empty() && field.problem.is_some());

        let mut words = SecretField::words(3);
        words.add("1. zoo\n2. art\r\n");
        assert_eq!(words.reveal(), "1. zoo 2. art");
        assert_eq!(words.count_words(), 2);
    }

    #[test]
    fn removing_leaves_nothing_after_it_is_cleared() {
        let mut field = SecretField::password();
        field.add("hunter2");
        for _ in 0..7 {
            field.remove_last(false);
        }
        field.clear();
        let capacity = field.text.capacity();
        // SAFETY: `zeroize` has written all of the buffer, up to its capacity.
        let memory = unsafe { std::slice::from_raw_parts(field.text.as_ptr(), capacity) };
        assert!(memory.iter().all(|byte| *byte == 0));
    }
}
