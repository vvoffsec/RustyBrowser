//! What the window shows and how it takes input, without the system's side of it: tests and pictures
//! use it without a screen.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::accesskit::{Action, ActionRequest, TreeUpdate};
use egui::epaint::{ClippedPrimitive, Primitive};
use egui::{
    Color32, Event, Id, ImeEvent, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Ui, Vec2,
};

use super::app::{self, App, Effect};
use super::field::Typed;
use super::gate::{Gate, Pressed};
use super::look::{self, IsFirstTab, Look};
use super::motion::{self, FRAME, IsStill, Ready};
use super::person::Message;
use super::question::{self, Card, Outcome};
use super::raster::{Canvas, Textures};
use crate::secret::SecretString;

/// The next question often comes right after an answer, and the window shouldn't flicker.
const LINGER: Duration = Duration::from_millis(300);
/// Checking a master password takes longer.
const LINGER_FOR_PASSWORD: Duration = Duration::from_secs(4);
/// About as high as the line at the bottom, if it takes two.
const FOOTER: f32 = 48.0;
/// egui needs a second look when things have changed their places.
const MOST_PASSES: usize = 4;
/// How long it takes in seconds until everything behind a question is dark.
const COVERING: f64 = 0.22;
/// Where a pointer goes that isn't allowed to touch anything any more.
const AWAY: Pos2 = Pos2::new(-1e6, -1e6);

/// What came from the keyboard, the mouse and so on. Positions are in pixels.
pub enum Input<'a> {
    Key {
        /// Which one it is on the keyboard.
        which: u32,
        key: Option<Key>,
        text: Option<&'a str>,
        is_pressed: bool,
        is_repeated: bool,
    },
    /// This key was down already when the window came to the front.
    Held(u32),
    /// An input method is working on this text, or has stopped if it's empty.
    Composing(&'a str),
    Composed(&'a str),
    Paste(SecretString),
    Modifiers(Modifiers),
    PointerMoved(Pos2),
    PointerGone,
    Button {
        button: PointerButton,
        is_pressed: bool,
    },
    /// In points.
    Wheel(Vec2),
    /// From a screen reader or the like.
    Access(ActionRequest),
    Dropped(PathBuf),
}

/// How big the window has to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    /// For everything that is in the vault.
    Full,
    /// Only for a question or for news.
    Small,
}

impl Size {
    /// The smallest that the person can make it, in points. Buttons don't fit into less.
    pub fn smallest(self) -> [f32; 2] {
        match self {
            Self::Full => [760.0, 480.0],
            Self::Small => [420.0, 420.0],
        }
    }
}

/// One picture that egui works out, and everything that it remembers for it.
struct Layer {
    context: egui::Context,
    textures: Textures,
    primitives: Vec<ClippedPrimitive>,
    pixels_per_point: f32,
    draw_again: Option<Instant>,
    cursor: egui::CursorIcon,
    /// Where text goes in a field that isn't secret.
    text_at: Option<Rect>,
}

/// What egui has to know each time.
#[derive(Clone, Copy)]
struct Screen {
    pixels: [u32; 2],
    scale: f32,
    is_dark: bool,
    is_focused: bool,
    /// The person has asked for less motion.
    is_still: bool,
    /// How soon a question can be answered, from 0 to 1.
    ready: f32,
    /// Since the start, in seconds.
    time: f64,
}

impl Layer {
    fn new(is_dark: bool) -> Self {
        let context = egui::Context::default();
        context.options_mut(|options| {
            options.zoom_with_keyboard = false;
            // These are pictures, and small ones look like squares unless they fit the pixels.
            options.tessellation_options.prerasterized_discs = false;
            // Or letting go of the mouse for a question takes the keyboard from a field.
            options.input_options.surrender_focus_on = egui::SurrenderFocusOn::Presses;
            options.max_passes = std::num::NonZeroUsize::MIN;
        });
        Look::when(is_dark).apply(&context);
        // Always worked out, so that a screen reader that comes later finds everything.
        context.enable_accesskit();
        Self {
            context,
            textures: Textures::default(),
            primitives: Vec::new(),
            pixels_per_point: 1.0,
            draw_again: None,
            cursor: egui::CursorIcon::Default,
            text_at: None,
        }
    }

    /// Works out everything once. Returns whether the picture has changed, and what screen readers
    /// get.
    fn pass(
        &mut self,
        screen: Screen,
        now: Instant,
        events: Vec<Event>,
        show: impl FnMut(&mut Ui),
    ) -> (bool, Option<TreeUpdate>, Option<String>) {
        let size = Vec2::new(screen.pixels[0] as f32, screen.pixels[1] as f32) / screen.scale;
        let is_tab = |event: &Event| {
            matches!(event, Event::Key { key: Key::Tab, pressed: true, modifiers, .. }
                if !modifiers.any())
        };
        let is_first_tab =
            events.iter().any(is_tab) && self.context.memory(|memory| memory.focused().is_none());
        self.context.data_mut(|data| {
            data.insert_temp(Id::NULL, IsFirstTab(is_first_tab));
            data.insert_temp(Id::NULL, IsStill(screen.is_still));
            data.insert_temp(Id::NULL, Ready(screen.ready));
        });
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            // The picture with all letters starts small, and grows when it's needed.
            max_texture_side: Some(2048),
            time: Some(screen.time),
            focused: screen.is_focused,
            events,
            ..Default::default()
        };
        if let Some(viewport) = input.viewports.get_mut(&egui::ViewportId::ROOT) {
            viewport.native_pixels_per_point = Some(screen.scale);
        }
        let mut output = self.context.run_ui(input, show);
        let mut changed = !output.textures_delta.is_empty();
        self.textures.apply(&mut output.textures_delta);
        self.pixels_per_point = output.pixels_per_point;
        let primitives = (self.context).tessellate(output.shapes, output.pixels_per_point);
        changed |= !is_same(&primitives, &self.primitives);
        self.primitives = primitives;
        let delay = output.viewport_output.get(&egui::ViewportId::ROOT);
        let delay = delay.map_or(Duration::MAX, |viewport| viewport.repaint_delay);
        self.draw_again = now.checked_add(delay);
        let platform = output.platform_output;
        self.cursor = platform.cursor_icon;
        self.text_at = platform.ime.map(|ime| ime.cursor_rect);
        let copied = platform
            .commands
            .into_iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text),
                // Nothing else is allowed, above all not to open links.
                _ => None,
            });
        (changed, platform.accesskit_update, copied)
    }
}

fn is_same(one: &[ClippedPrimitive], other: &[ClippedPrimitive]) -> bool {
    one.len() == other.len()
        && one.iter().zip(other).all(|(one, other)| {
            one.clip_rect == other.clip_rect
                && matches!(
                    (&one.primitive, &other.primitive),
                    (Primitive::Mesh(one), Primitive::Mesh(other)) if one == other
                )
        })
}

/// A question or news on top of everything else.
struct Top {
    card: Option<Card>,
    /// The question was answered with a master password, which takes a moment to check.
    is_checking: bool,
    /// Nobody answered the last question in time. The person may still be typing the master password
    /// for it. So the window stays in front and takes the keys until they close it: otherwise the
    /// rest would go to the window behind, such as a website.
    has_run_out: bool,
    layer: Layer,
    /// To put it in the middle.
    height: f32,
    /// When it came, in seconds.
    since: f64,
}

pub struct View {
    pub app: App,
    main: Option<Layer>,
    top: Option<Top>,
    /// The window stays until then, in case there's another question.
    lingers_until: Option<Instant>,
    gate: Gate,
    /// Input goes through the gate. Always for questions, and after one for what was below it.
    is_guarded: bool,
    /// The person has just gone to another page here, and may type on without looking. So letters
    /// for its field for secrets, and correcting them, don't have to wait.
    takes_letters: bool,
    /// The person has asked for what is in the clipboard, and has done nothing else since then. So it
    /// goes where they wanted it, however long another program takes to hand it out. This is its
    /// number, because an older one may come first.
    awaits_paste: Option<u64>,
    /// How often the person has asked for that.
    pastes: u64,
    /// Something was left out that may have been meant for the main window. Its field for secrets
    /// says so, as soon as it has the keyboard again.
    has_missed: bool,
    /// Whether what the input method is working on began in time.
    composing: Option<bool>,
    typed: Typed,
    screen: Screen,
    start: Instant,
    pointer: Pos2,
    modifiers: Modifiers,
    /// The system's handle of the window, for Windows Hello.
    pub handle: isize,
    /// Something has to be drawn.
    pub is_changed: bool,
    pub access: Option<TreeUpdate>,
    /// The browser asked for the window, which may be behind others.
    pub wants_front: bool,
}

impl View {
    pub fn new(app: App, now: Instant) -> Self {
        Self {
            app,
            main: None,
            top: None,
            lingers_until: None,
            gate: Gate::default(),
            is_guarded: false,
            takes_letters: false,
            awaits_paste: None,
            pastes: 0,
            has_missed: false,
            composing: None,
            typed: Typed::default(),
            screen: Screen {
                // A question is laid out once before there is a window.
                pixels: [520, 480],
                scale: 1.0,
                is_dark: false,
                is_focused: false,
                // Until the system says that motion is welcome.
                is_still: true,
                ready: 1.0,
                time: 0.0,
            },
            start: now,
            pointer: AWAY,
            modifiers: Modifiers::default(),
            handle: 0,
            is_changed: false,
            access: None,
            wants_front: false,
        }
    }

    /// `None` if no window is needed.
    pub fn size(&self) -> Option<Size> {
        if self.app.is_open {
            Some(Size::Full)
        } else {
            let is_needed = self.has_question()
                || self.has_run_out()
                || self.lingers_until.is_some()
                || self.has_news();
            is_needed.then_some(Size::Small)
        }
    }

    /// How high the window has to be for a question or news, in points.
    pub fn height(&self) -> f32 {
        self.top.as_ref().map_or(0.0, |top| top.height) + 2.0 * look::FAR + FOOTER
    }

    pub fn has_question(&self) -> bool {
        self.top.as_ref().is_some_and(|top| top.card.is_some())
    }

    fn has_run_out(&self) -> bool {
        self.top.as_ref().is_some_and(|top| top.has_run_out)
    }

    fn has_news(&self) -> bool {
        !self.app.news.is_empty()
    }

    /// Whether text goes to a field for secrets.
    pub fn wants_secret(&self) -> bool {
        self.typed.is_wanted
    }

    /// Where text goes, in points, if that's a field for ordinary text.
    pub fn text_at(&self) -> Option<Rect> {
        self.layer().and_then(|layer| layer.text_at)
    }

    pub fn cursor(&self) -> egui::CursorIcon {
        self.layer().map(|layer| layer.cursor).unwrap_or_default()
    }

    #[cfg(test)]
    pub fn context(&self) -> &egui::Context {
        &self.layer().expect("a window").context
    }

    /// The one that gets the input.
    fn layer(&self) -> Option<&Layer> {
        let top = self.top.as_ref().map(|top| &top.layer);
        top.or(self.main.as_ref())
    }

    /// Since the start.
    fn seconds(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.start).as_secs_f64()
    }

    /// Takes a message for the window. False if it was the last one.
    pub fn hear(&mut self, message: Message, now: Instant) -> bool {
        self.app.desk.now = now;
        match message {
            Message::Ask(ask) => {
                self.leave_main(now);
                // Everything behind it is dark already if this one follows another.
                let since = (self.top.as_ref()).map_or_else(|| self.seconds(now), |top| top.since);
                self.top = Some(Top {
                    card: Some(Card::new(ask, self.has_run_out())),
                    is_checking: false,
                    has_run_out: false,
                    layer: Layer::new(self.screen.is_dark),
                    height: 300.0,
                    since,
                });
                self.lingers_until = None;
                self.guard();
            }
            Message::Close => {
                if let Some(top) = &mut self.top
                    && top.card.as_ref().is_some_and(|card| !card.is_waiting)
                {
                    top.card = None;
                    top.has_run_out = true;
                    top.layer = Layer::new(self.screen.is_dark);
                    self.guard();
                } else if !self.has_run_out() {
                    self.close_question(false, now);
                }
            }
            Message::Backups(found) => {
                self.app.news.hear(found);
                self.lingers_until = None;
                // Everything below the news moves down.
                self.guard();
            }
            // Nothing changes, or a browser that asks all the time could keep the person from typing.
            Message::Show if self.app.is_open && self.gate.is_in_front() => {}
            Message::Show => {
                self.app.open();
                if self.lingers_until.is_none() {
                    // News have their place in the main window.
                    self.top
                        .take_if(|top| top.card.is_none() && !top.has_run_out);
                }
                self.wants_front = true;
                // The person is doing something in the browser, and may click just now.
                self.guard();
            }
            Message::Pasted(number, text) => {
                let is_awaited = self.awaits_paste.take_if(|it| *it == number).is_some();
                if let Some(text) = text.filter(|_| is_awaited) {
                    self.input(Input::Paste(text), now);
                }
            }
            Message::CanSetUp(can) => self.app.desk.can_set_up = can,
            Message::SetUp(Ok(_)) => {
                let text = "It works once you have typed your master password again.";
                self.app.desk.toast(text);
            }
            Message::SetUp(Err(error)) => {
                (self.app.news).failed("Windows Hello couldn't be set up.", &app::explain(&error));
                self.guard();
            }
            Message::End => return false,
        }
        self.refresh(now);
        true
    }

    /// There is no window, so nobody can answer or read anything.
    pub fn give_up(&mut self) {
        self.top = None;
        self.lingers_until = None;
        self.app.news.close();
        self.close_all();
    }

    /// Frees everything that only an open window needs.
    pub fn close_all(&mut self) {
        self.app.close();
        self.app.desk.effects.clear();
        self.main = None;
        self.top = None;
        self.lingers_until = None;
        self.typed.wipe();
        self.typed.is_wanted = false;
        self.composing = None;
        self.is_guarded = false;
        self.gate = Gate::default();
        self.screen.is_focused = false;
        self.app.desk.is_in_front = false;
        self.pointer = AWAY;
        self.modifiers = Modifiers::default();
        self.access = None;
    }

    /// The person closed the window with the system's own button.
    pub fn close_button(&mut self, now: Instant) {
        if self.has_question() || self.has_run_out() {
            // Dropping the question is a no.
            self.close_question(false, now);
            self.lingers_until = None;
        } else if self.app.is_open {
            self.app.close();
            // There may be news left to show, without what was on the screen until now.
            self.main = None;
        } else {
            self.app.news.close();
            self.lingers_until = None;
        }
        self.refresh(now);
    }

    fn close_question(&mut self, with_password: bool, now: Instant) {
        let Some(top) = &mut self.top else {
            return;
        };
        if self.app.is_open {
            self.top = None;
        } else {
            // A new context, because the last one knows what was asked and typed.
            top.card = None;
            top.is_checking = with_password;
            top.has_run_out = false;
            top.layer = Layer::new(self.screen.is_dark);
            let time = if with_password {
                LINGER_FOR_PASSWORD
            } else {
                LINGER
            };
            self.lingers_until = Some(now + time);
        }
        self.guard();
    }

    /// Everything that is pressed now is for something else that was there.
    fn guard(&mut self) {
        self.gate.close();
        self.is_guarded = true;
        self.takes_letters = false;
        self.drop_paste();
        // The time starts when it's painted, also if it looks the same.
        self.is_changed = true;
        self.composing = self.composing.map(|_| false);
        self.typed.wipe();
    }

    /// Lets go of everything in the main window, which gets no input for a while.
    fn leave_main(&mut self, now: Instant) {
        if self.main.is_some() && self.top.is_none() {
            self.drop_paste();
            let release = |button| Event::PointerButton {
                pos: AWAY,
                button,
                pressed: false,
                modifiers: Modifiers::default(),
            };
            let events = vec![
                Event::PointerMoved(AWAY),
                release(PointerButton::Primary),
                release(PointerButton::Secondary),
                Event::PointerGone,
                Event::Ime(ImeEvent::Preedit {
                    text: String::new(),
                    active_range_chars: None,
                }),
                Event::WindowFocused(false),
            ];
            self.run_main(events, now);
        }
    }

    pub fn resize(&mut self, pixels: [u32; 2], scale: f32, now: Instant) {
        if pixels[0] == 0 || pixels[1] == 0 {
            return self.cover(true, now);
        }
        self.settle();
        self.gate.cover(false);
        self.screen.pixels = pixels;
        self.screen.scale = scale;
        self.is_changed = true;
        self.refresh(now);
    }

    pub fn set_dark(&mut self, is_dark: bool, now: Instant) {
        self.screen.is_dark = is_dark;
        let top = self.top.as_mut().map(|top| &mut top.layer);
        for layer in self.main.iter_mut().chain(top) {
            Look::when(is_dark).apply(&layer.context);
        }
        self.refresh(now);
    }

    /// Whether the person has asked their system for less motion.
    pub fn set_still(&mut self, is_still: bool, now: Instant) {
        self.screen.is_still = is_still;
        self.refresh(now);
    }

    pub fn focus(&mut self, is_focused: bool, now: Instant) {
        self.app.desk.now = now;
        self.screen.is_focused = is_focused;
        self.gate.focus(is_focused);
        self.takes_letters = false;
        self.drop_paste();
        self.is_changed = true;
        self.composing = self.composing.map(|_| false);
        self.app.set_in_front(is_focused);
        if !is_focused {
            self.modifiers = Modifiers::default();
        }
        self.run_behind(now);
        self.run(vec![Event::WindowFocused(is_focused)], now);
    }

    /// Whether other windows hide this one, or it's minimized.
    pub fn cover(&mut self, is_covered: bool, now: Instant) {
        self.app.desk.now = now;
        self.gate.cover(is_covered);
        self.app.set_in_front(self.screen.is_focused && !is_covered);
        self.is_changed = true;
        self.refresh(now);
    }

    /// The last picture is on the screen now.
    pub fn painted(&mut self, now: Instant) {
        self.gate.shown(now);
        if self.has_question()
            && self.gate.progress(now) < 1.0
            && let Some(top) = &mut self.top
        {
            // Shows how soon it can be answered.
            top.layer.draw_again = now.checked_add(FRAME);
        }
    }

    fn counts(&mut self, what: Pressed, is_pressed: bool, is_repeated: bool) -> bool {
        // A key that is still held down began before, however long that takes.
        if !is_repeated {
            self.settle();
        }
        if !self.is_guarded {
            true
        } else if is_pressed {
            self.gate.press(what, is_repeated)
        } else {
            self.gate.release(what)
        }
    }

    /// What was below a question can be used as always, once the person had time to see it.
    fn settle(&mut self) {
        if self.is_guarded && !self.has_question() && self.gate.is_open() {
            self.is_guarded = false;
        }
    }

    fn is_open(&mut self) -> bool {
        self.settle();
        !self.is_guarded || self.gate.is_open()
    }

    pub fn input(&mut self, input: Input<'_>, now: Instant) {
        self.app.desk.now = now;
        let mut events = Vec::with_capacity(2);
        let does_something = matches!(
            input,
            Input::Key {
                is_pressed: true,
                is_repeated: false,
                ..
            } | Input::Button {
                is_pressed: true,
                ..
            } | Input::Composed(_)
                | Input::Access(_)
                | Input::Dropped(_)
        );
        if does_something && self.awaits_paste.is_some() {
            self.drop_paste();
            // Before the focus moves.
            self.refresh(now);
        }
        match input {
            Input::Key {
                which,
                key,
                text,
                is_pressed,
                is_repeated,
            } => {
                if self.gate.is_held(which) {
                    if !is_pressed {
                        self.gate.let_go(which);
                    }
                    return;
                }
                let is_command = self.modifiers.command || self.modifiers.ctrl;
                let is_new = is_pressed && !is_repeated && (key.is_some() || text.is_some());
                let letters = text.filter(|text| !is_command && !text.contains(is_no_letter));
                let is_typing = letters.is_some() || key == Some(Key::Backspace);
                let counts = self.counts(Pressed::Key(which), is_pressed, is_repeated)
                    || self.takes_letters && self.typed.is_wanted && is_new && is_typing;
                let is_used = counts && key.is_some_and(is_for_buttons);
                if is_new && !is_used && !self.takes_text() {
                    self.gate.wait_again(now);
                }
                if !counts {
                    if is_new && is_typing {
                        self.miss(now);
                    }
                    return;
                }
                if let Some(key) = key
                    && (!self.typed.is_wanted || is_for_secrets(key, self.modifiers))
                {
                    events.push(Event::Key {
                        key,
                        physical_key: None,
                        pressed: is_pressed,
                        repeat: is_repeated,
                        modifiers: self.modifiers,
                    });
                    if is_pressed && self.modifiers.command && !self.typed.is_wanted {
                        match key {
                            Key::C => events.push(Event::Copy),
                            Key::X => events.push(Event::Cut),
                            _ => {}
                        }
                    }
                }
                if let Some(text) = letters
                    && is_pressed
                {
                    self.add_text(text, &mut events, Event::Text);
                }
            }
            Input::Held(which) => return self.gate.hold(which),
            Input::Composing(text) => {
                if text.is_empty() {
                    // The text itself comes after this.
                    if self.composing.is_none() {
                        return;
                    }
                } else if self.composing.is_none() {
                    self.composing = Some(self.is_open());
                }
                if self.typed.is_wanted || self.composing == Some(false) {
                    return;
                }
                events.push(Event::Ime(ImeEvent::Preedit {
                    text: text.into(),
                    active_range_chars: None,
                }));
            }
            Input::Composed(text) => {
                let is_open = self.is_open();
                if !self.composing.take().unwrap_or(is_open) || !is_open {
                    return self.miss(now);
                }
                let event = |text| Event::Ime(ImeEvent::Commit(text));
                self.add_text(text, &mut events, event);
            }
            Input::Paste(text) => {
                if !self.is_open() {
                    return self.miss(now);
                }
                self.add_text(text.reveal(), &mut events, Event::Paste);
            }
            Input::Modifiers(modifiers) => {
                self.modifiers = modifiers;
                events.push(Event::ModifiersChanged(modifiers));
            }
            Input::PointerMoved(position) => {
                self.pointer = position / self.screen.scale;
                events.push(Event::PointerMoved(self.pointer));
            }
            Input::PointerGone => {
                self.pointer = AWAY;
                events.push(Event::PointerGone);
            }
            Input::Button { button, is_pressed } => {
                let which = Pressed::Button(button as u32);
                if !self.counts(which, is_pressed, false) {
                    return;
                }
                events.push(Event::PointerButton {
                    pos: self.pointer,
                    button,
                    pressed: is_pressed,
                    modifiers: self.modifiers,
                });
            }
            Input::Wheel(delta) => {
                if !self.is_open() {
                    return;
                }
                // egui doesn't know it yet on a new page.
                events.push(Event::PointerMoved(self.pointer));
                events.push(Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: self.modifiers,
                });
            }
            Input::Access(request) => {
                // Moving the focus does no harm.
                if request.action != Action::Focus && !self.is_open() {
                    return;
                }
                events.push(Event::AccessKitActionRequest(request));
            }
            Input::Dropped(path) => {
                if self.has_question() || !self.app.is_open {
                    return;
                }
                self.app.drop_file(path);
            }
        }
        self.run(events, now);
    }

    /// Something came too soon. It may have been meant for what is behind a question.
    fn miss(&mut self, now: Instant) {
        self.has_missed |= self.app.is_open;
        self.refresh(now);
    }

    /// If it still comes, that's too late. Questions ask again if a password is wrong.
    fn drop_paste(&mut self) {
        self.has_missed |= self.awaits_paste.take().is_some() && self.top.is_none();
    }

    fn takes_text(&self) -> bool {
        self.typed.is_wanted || self.text_at().is_some()
    }

    /// If this key asks for what is in the clipboard: the number for [`Message::Pasted`].
    pub fn wants_paste(&mut self, which: u32, key: Option<Key>) -> Option<u64> {
        let Modifiers { command, shift, .. } = self.modifiers;
        let is_paste = match key {
            _ if self.gate.is_held(which) => false,
            Some(Key::V) => command,
            Some(Key::Insert) => shift,
            Some(Key::Paste) => true,
            _ => false,
        };
        if !is_paste {
            return None;
        }
        if !self.is_open() {
            self.miss(self.app.desk.now);
            return None;
        }
        self.pastes += 1;
        self.awaits_paste = Some(self.pastes);
        self.awaits_paste
    }

    /// Text goes either to a field for secrets or to egui.
    fn add_text(&mut self, text: &str, events: &mut Vec<Event>, event: impl Fn(String) -> Event) {
        if self.typed.is_wanted {
            self.typed.add(text);
        } else {
            events.push(event(text.into()));
        }
    }

    /// Looks at replies and at the clock, once there is no more input that waits.
    pub fn wake(&mut self, now: Instant) {
        self.gate.look(now);
        let mut is_due = self.app.wake(now);
        if self.lingers_until.is_some_and(|until| now >= until) {
            self.lingers_until = None;
            self.top = None;
            // There may be something behind it.
            self.guard();
            is_due = true;
        }
        let layers = [self.main.as_ref(), self.top.as_ref().map(|top| &top.layer)];
        is_due |= (layers.iter().flatten())
            .any(|layer| layer.draw_again.is_some_and(|again| now >= again));
        if is_due {
            self.refresh(now);
        }
    }

    /// When [`View::wake`] has something to do next.
    pub fn wake_at(&self) -> Option<Instant> {
        let main = self.main.as_ref().and_then(|layer| layer.draw_again);
        let top = self.top.as_ref().and_then(|top| top.layer.draw_again);
        let gate = self.gate.look_at().filter(|_| self.is_guarded);
        [self.app.wake_at(), self.lingers_until, main, top, gate]
            .into_iter()
            .flatten()
            .min()
    }

    /// Works out everything again, without any input.
    pub fn refresh(&mut self, now: Instant) {
        self.run_behind(now);
        self.run(Vec::new(), now);
    }

    /// Works out what is behind a question, where a secret may have to vanish.
    fn run_behind(&mut self, now: Instant) {
        self.screen.time = self.seconds(now);
        self.app.desk.now = now;
        for _ in 0..MOST_PASSES {
            if self.top.is_none() || !self.app.is_open || self.run_main(Vec::new(), now) {
                break;
            }
        }
    }

    fn run(&mut self, mut events: Vec<Event>, now: Instant) {
        self.screen.time = self.seconds(now);
        self.app.desk.now = now;
        // Something may close the question, or show news, and then there's another layer to show.
        for _ in 0..MOST_PASSES {
            let is_done = if self.app.is_open && self.top.is_none() {
                self.run_main(std::mem::take(&mut events), now)
            } else {
                self.run_top(std::mem::take(&mut events), now)
            };
            if is_done {
                break;
            }
        }
        self.typed.wipe();
    }

    /// True if nothing has to be worked out again right now.
    fn run_main(&mut self, events: Vec<Event>, now: Instant) -> bool {
        let is_in_front = self.top.is_none();
        let screen = Screen {
            is_focused: self.screen.is_focused && is_in_front,
            // Nobody has to see anything move behind a question or another window.
            is_still: self.screen.is_still || self.gate.is_covered() || !is_in_front,
            ..self.screen
        };
        let layer = (self.main).get_or_insert_with(|| Layer::new(self.screen.is_dark));
        let mut nothing = Typed::default();
        let typed = if is_in_front {
            &mut self.typed
        } else {
            &mut nothing
        };
        typed.is_wanted = false;
        // No field has the focus while the window doesn't.
        typed.has_missed = screen.is_focused && std::mem::take(&mut self.has_missed);
        let is_by_person = events.iter().any(is_press);
        let app = &mut self.app;
        let (is_changed, access, copied) =
            layer.pass(screen, now, events, |ui| app.show(ui, typed));
        if let Some(text) = copied {
            app.desk.copy(SecretString::new(text));
        }
        self.is_changed |= is_changed;
        if is_in_front && access.is_some() {
            self.access = access;
        }
        let mut is_done = layer.draw_again.is_none_or(|again| again > now);
        let effects = &mut app.desk.effects;
        let is_guarded = effects.iter().any(|it| matches!(it, Effect::Guard));
        let has_moved = effects.iter().any(|it| matches!(it, Effect::Wait));
        effects.retain(|effect| !matches!(effect, Effect::Wait));
        let count = effects.len();
        effects.retain(|effect| !matches!(effect, Effect::Forget | Effect::Guard));
        if effects.len() < count {
            let focused = layer.context.memory(|memory| memory.focused());
            *layer = Layer::new(self.screen.is_dark);
            if let Some(id) = focused {
                layer.context.memory_mut(|memory| memory.request_focus(id));
            }
            is_done = false;
        }
        if !is_done {
            layer.draw_again = now.checked_add(FRAME);
        }
        let is_over = is_done || !app.is_open;
        if (is_guarded || has_moved) && is_in_front {
            self.guard();
            self.takes_letters = is_by_person && !has_moved;
        }
        is_over
    }

    /// Shows a question, news, or nothing for a moment.
    fn run_top(&mut self, events: Vec<Event>, now: Instant) -> bool {
        if self.size().is_none() {
            self.top = None;
            return true;
        }
        let is_dark = self.screen.is_dark;
        let top = self.top.get_or_insert_with(|| Top {
            card: None,
            is_checking: false,
            has_run_out: false,
            layer: Layer::new(is_dark),
            height: 300.0,
            since: self.screen.time,
        });
        let is_alone = !self.app.is_open;
        let screen = Screen {
            is_still: self.screen.is_still || self.gate.is_covered(),
            ready: if top.card.is_some() {
                self.gate.progress(now)
            } else {
                1.0
            },
            ..self.screen
        };
        let news = &mut self.app.news;
        let (card, typed, handle) = (&mut top.card, &mut self.typed, self.handle);
        // What is typed now may be the rest of a password, and is only wiped.
        typed.is_wanted = top.has_run_out;
        let mut outcome = None;
        let mut is_closed = false;
        let mut height = top.height;
        let (last_height, is_checking) = (top.height, top.is_checking);
        let has_run_out = top.has_run_out;
        let (is_changed, access, copied) = top.layer.pass(screen, now, events, |ui| {
            let mut all = ui.max_rect();
            if is_alone {
                ui.painter().rect_filled(all, 0.0, Look::of(ui).page);
                all.max.y = app::footer(ui, all);
            }
            let mut ui = ui.new_child(egui::UiBuilder::new().id_salt("top").max_rect(all));
            if card.is_none() && !has_run_out && news.is_empty() {
                if is_checking {
                    app::working(&mut ui, "Checking your password…");
                }
                return;
            }
            look::page(&mut ui, "question", question::WIDTH, |ui| {
                ui.add_space(
                    ((all.height() - last_height) / 2.0 - look::FAR)
                        .max(0.0)
                        .floor(),
                );
                let start = ui.cursor().top();
                if let Some(card) = card {
                    outcome = card.show(ui, typed, handle);
                } else if has_run_out {
                    is_closed = question::has_run_out(ui);
                } else {
                    news.contents(ui, f32::INFINITY);
                }
                height = ui.min_rect().bottom() - start;
            });
        });
        // Nothing here can be copied.
        drop(copied);
        self.is_changed |= is_changed;
        let is_covering =
            !is_alone && !screen.is_still && screen.time - top.since < COVERING + 0.05;
        // What is behind it gets darker.
        self.is_changed |= is_covering;
        if is_covering || (screen.ready < 1.0 && self.gate.is_seen()) {
            let soon = now.checked_add(FRAME);
            top.layer.draw_again = top.layer.draw_again.min(soon).or(soon);
        }
        if access.is_some() {
            self.access = access;
        }
        top.height = height;
        let is_moved = (height - last_height).abs() > 0.5;
        let is_done = !is_moved && top.layer.draw_again.is_none_or(|again| again > now);
        if !is_done {
            top.layer.draw_again = now.checked_add(FRAME);
        }
        if is_closed {
            self.close_question(false, now);
            return false;
        }
        match outcome {
            Some(Outcome::Answered { with_password }) => {
                self.close_question(with_password, now);
                false
            }
            // The answer has made room for something else.
            Some(Outcome::Waiting) => false,
            Some(Outcome::Uncovered) => {
                // No button is chosen in the new one.
                top.layer = Layer::new(is_dark);
                self.guard();
                false
            }
            None => is_done,
        }
    }

    /// Draws everything that is in the window.
    pub fn draw(&mut self, pixels: &mut [u32]) {
        self.is_changed = false;
        let [width, height] = self.screen.pixels.map(|side| side as usize);
        let mut canvas = Canvas {
            pixels,
            width,
            height,
        };
        canvas.fill(Look::when(self.screen.is_dark).page);
        let main = self.main.as_ref().filter(|_| self.app.is_open);
        if let Some(layer) = main {
            canvas.draw(&layer.primitives, layer.pixels_per_point, &layer.textures);
            if let Some(top) = &self.top {
                let part = if self.screen.is_still {
                    1.0
                } else {
                    motion::ease(((self.screen.time - top.since) / COVERING) as f32)
                };
                canvas.cover(Color32::from_black_alpha((120.0 * part) as u8));
            }
        }
        if let Some(Top { layer, .. }) = &self.top {
            canvas.draw(&layer.primitives, layer.pixels_per_point, &layer.textures);
        }
    }
}

/// Whether the person has used a button with this, or a program that helps them has.
fn is_press(event: &Event) -> bool {
    matches!(
        event,
        Event::Key { .. } | Event::PointerButton { .. } | Event::AccessKitActionRequest(_)
    )
}

/// Keys that have a meaning where there are only buttons.
fn is_for_buttons(key: Key) -> bool {
    let is_arrow = matches!(
        key,
        Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp | Key::ArrowDown
    );
    is_arrow || matches!(key, Key::Tab | Key::Enter | Key::Space | Key::Escape)
}

/// Keys that have a meaning in a field for secrets. egui remembers all the others for a moment, and
/// they would tell it what is typed.
fn is_for_secrets(key: Key, modifiers: Modifiers) -> bool {
    match key {
        Key::Tab
        | Key::Enter
        | Key::Escape
        | Key::Backspace
        | Key::Delete
        | Key::ArrowLeft
        | Key::ArrowRight
        | Key::Home
        | Key::End => true,
        Key::A => modifiers.command,
        _ => false,
    }
}

/// Some keys come with a number instead of a letter, such as Delete, and macOS uses its own range.
fn is_no_letter(letter: char) -> bool {
    letter.is_control() || ('\u{e000}'..='\u{f8ff}').contains(&letter)
}
