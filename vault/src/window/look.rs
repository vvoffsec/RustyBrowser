//! Colors, sizes and the few kinds of things that all screens are made of.

use std::borrow::Cow;

use egui::emath::GuiRounding;
use egui::epaint::RectShape;
use egui::{
    Align, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Layout, Margin, Painter, Pos2, Rect, Response, RichText, Sense, Shape, Stroke, StrokeKind,
    TextEdit, TextStyle, Ui, Vec2, pos2, vec2,
};

use super::motion::{self, Glide};

/// Space between things that belong together, between parts of a card, and between cards.
pub const NEAR: f32 = 8.0;
pub const APART: f32 = 16.0;
pub const FAR: f32 = 28.0;

const ROUND: u8 = 8;
/// How wide the names are that stand to the left of what they name.
const NAMES: f32 = 116.0;
const SECRET_FONT: FontId = FontId::new(16.0, FontFamily::Monospace);

pub struct Look {
    is_dark: bool,
    pub page: Color32,
    /// The list, and the line at the bottom.
    pub side: Color32,
    pub card: Color32,
    /// Text fields and quiet buttons.
    pub quiet: Color32,
    pub quiet_hovered: Color32,
    pub line: Color32,
    /// The metal parts of a lock.
    pub iron: Color32,
    pub text: Color32,
    pub muted: Color32,
    /// The one color that stands out. White can be read on it.
    pub accent: Color32,
    pub accent_hovered: Color32,
    /// The same as text, which needs more contrast.
    pub accent_text: Color32,
    pub selection: Color32,
    pub danger: Color32,
    pub danger_text: Color32,
    pub good_text: Color32,
    good_fill: Color32,
    pub warning_text: Color32,
    pub warning_fill: Color32,
    problem_fill: Color32,
}

const fn rgb(code: u32) -> Color32 {
    let [_, r, g, b] = code.to_be_bytes();
    Color32::from_rgb(r, g, b)
}

// Iron, and rust only where something matters.
static LIGHT: Look = Look {
    is_dark: false,
    page: rgb(0xf6f7f7),
    side: rgb(0xebeded),
    card: rgb(0xffffff),
    quiet: rgb(0xeff1f1),
    quiet_hovered: rgb(0xe2e5e6),
    line: rgb(0xdadedf),
    iron: rgb(0xa9b0b3),
    text: rgb(0x16191b),
    muted: rgb(0x596064),
    accent: rgb(0xb9481a),
    accent_hovered: rgb(0xa03c13),
    accent_text: rgb(0xa23d14),
    selection: rgb(0xf6ddd1),
    danger: rgb(0xb3261e),
    danger_text: rgb(0xb3261e),
    good_text: rgb(0x1b6a43),
    good_fill: rgb(0xe1f1e8),
    warning_text: rgb(0x714700),
    warning_fill: rgb(0xfbefd6),
    problem_fill: rgb(0xfbe8e6),
};

static DARK: Look = Look {
    is_dark: true,
    page: rgb(0x151718),
    side: rgb(0x0f1112),
    card: rgb(0x1c1f20),
    quiet: rgb(0x24282a),
    quiet_hovered: rgb(0x303538),
    line: rgb(0x2f3437),
    iron: rgb(0x565e62),
    text: rgb(0xecefef),
    muted: rgb(0x9fa7ab),
    accent: rgb(0xc04e1e),
    accent_hovered: rgb(0xa94316),
    accent_text: rgb(0xf3946a),
    selection: rgb(0x47291c),
    danger: rgb(0xbd362c),
    danger_text: rgb(0xff9c93),
    good_text: rgb(0x7fd3a4),
    good_fill: rgb(0x1a3125),
    warning_text: rgb(0xf5cc85),
    warning_fill: rgb(0x34291a),
    problem_fill: rgb(0x3f201e),
};

/// For names and headings.
pub fn strong(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("strong".into()))
}

/// Ours first. egui's own come after them, for rare letters.
fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let own: [(&str, FontFamily, &'static [u8]); 3] = [
        (
            "sans",
            FontFamily::Proportional,
            include_bytes!("../../fonts/VaultSans.ttf"),
        ),
        (
            "mono",
            FontFamily::Monospace,
            include_bytes!("../../fonts/VaultMono.ttf"),
        ),
        (
            "strong",
            FontFamily::Name("strong".into()),
            include_bytes!("../../fonts/VaultSansMedium.ttf"),
        ),
    ];
    let others = fonts.families.get(&FontFamily::Proportional).cloned();
    for (name, family, bytes) in own {
        (fonts.font_data).insert(name.into(), FontData::from_static(bytes).into());
        let all = fonts.families.entry(family);
        let all = all.or_insert_with(|| others.clone().unwrap_or_default());
        all.insert(0, name.into());
    }
    fonts
}

impl Look {
    pub fn of(ui: &Ui) -> &'static Self {
        Self::when(ui.visuals().dark_mode)
    }

    pub fn when(is_dark: bool) -> &'static Self {
        if is_dark { &DARK } else { &LIGHT }
    }

    /// Makes egui's own parts fit in.
    pub fn apply(&self, context: &egui::Context) {
        let theme = if self.is_dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        context.set_theme(theme);
        context.set_fonts(fonts());
        context.style_mut_of(theme, |style| {
            style.text_styles = [
                (TextStyle::Small, FontId::proportional(13.0)),
                (TextStyle::Body, FontId::proportional(15.0)),
                (TextStyle::Button, FontId::proportional(15.0)),
                (TextStyle::Heading, strong(26.0)),
                (TextStyle::Monospace, SECRET_FONT),
            ]
            .into();
            style.animation_time = 0.0;
            style.interaction.selectable_labels = false;
            style.spacing.item_spacing = vec2(NEAR, NEAR);
            style.spacing.button_padding = vec2(16.0, 9.0);
            style.spacing.interact_size.y = 26.0;
            style.spacing.icon_width = 20.0;
            style.spacing.icon_spacing = 10.0;
            style.spacing.icon_width_inner = 12.0;
            // Beside the contents, which don't move when it appears.
            style.spacing.scroll = egui::style::ScrollStyle {
                dormant_handle_opacity: 0.5,
                ..egui::style::ScrollStyle::floating()
            };
            let visuals = &mut style.visuals;
            visuals.override_text_color = Some(self.text);
            visuals.weak_text_color = Some(self.muted);
            visuals.panel_fill = self.page;
            visuals.window_fill = self.card;
            visuals.extreme_bg_color = self.quiet;
            visuals.selection.bg_fill = self.selection;
            visuals.selection.stroke = Stroke::new(1.0, self.text);
            // It would jump. See [`caret`].
            visuals.text_cursor.stroke = Stroke::NONE;
            visuals.text_cursor.blink = false;
            let widgets = &mut visuals.widgets;
            for (state, fill, edge) in [
                (&mut widgets.noninteractive, self.card, self.line),
                (&mut widgets.inactive, self.quiet, self.muted),
                (&mut widgets.hovered, self.quiet_hovered, self.text),
                (&mut widgets.active, self.quiet_hovered, self.accent_text),
            ] {
                state.bg_fill = fill;
                state.weak_bg_fill = fill;
                state.bg_stroke = Stroke::new(1.0, edge);
                state.fg_stroke = Stroke::new(1.5, self.text);
                state.corner_radius = CornerRadius::same(5);
                state.expansion = 0.0;
            }
        });
    }
}

/// Our fonts have the same box for every letter that they lack. So those are shown by their codes, or
/// two names could look the same.
pub fn readable<'a>(ui: &Ui, text: &'a str) -> Cow<'a, str> {
    let font = FontId::default();
    ui.fonts_mut(|fonts| {
        if fonts.has_glyphs(&font, text) {
            return text.into();
        }
        let mut shown = String::new();
        let mut is_code = false;
        for letter in text.chars() {
            let was_code = std::mem::replace(&mut is_code, !fonts.has_glyph(&font, letter));
            if is_code {
                shown.push(if was_code { ' ' } else { '[' });
                shown += &format!("U+{:04X}", u32::from(letter));
            } else {
                shown.extend(was_code.then_some(']'));
                shown.push(letter);
            }
        }
        shown.extend(is_code.then_some(']'));
        shown.into()
    })
}

/// The start and the end of a text that is too long for its line: the end of a website or a file
/// says the most about it.
fn shorten(ui: &Ui, text: &str, font: &FontId, width: f32) -> String {
    let letters: Vec<_> = ui.fonts_mut(|fonts| {
        let with_width = |letter| (letter, fonts.glyph_width(font, letter));
        text.chars().map(with_width).collect()
    });
    if letters.iter().map(|(_, width)| width).sum::<f32>() <= width {
        return text.into();
    }
    let mut room = width - ui.fonts_mut(|fonts| fonts.glyph_width(font, '…'));
    let (mut start, mut end) = (0, letters.len());
    while start < end {
        let takes_end = start + end >= letters.len();
        let place = if takes_end { end - 1 } else { start };
        room -= letters[place].1;
        if room < 0.0 {
            break;
        }
        if takes_end {
            end -= 1;
        } else {
            start += 1;
        }
    }
    let part = |letters: &[(char, f32)]| letters.iter().map(|(letter, _)| *letter).collect();
    let (first, last): (String, String) = (part(&letters[..start]), part(&letters[end..]));
    format!("{first}…{last}")
}

/// The name of something in a list and more about it, each on one line. `left` is the room for a
/// picture.
pub fn two_lines(ui: &Ui, rect: Rect, left: f32, name: &str, about: &str) {
    let look = Look::of(ui);
    let mut top = rect.left_center() + vec2(left, -18.0);
    for (text, font, color) in [
        (name, strong(14.5), look.text),
        (about, FontId::proportional(13.0), look.muted),
    ] {
        let text = shorten(ui, &readable(ui, text), &font, rect.width() - left - 12.0);
        ui.painter().text(top, Align2::LEFT_TOP, text, font, color);
        top.y += 19.0;
    }
}

pub fn heading(ui: &mut Ui, text: &str) {
    let size = strong(26.0);
    let text = readable(ui, text);
    ui.label(RichText::new(text).font(size).color(Look::of(ui).text));
    ui.add_space(2.0);
}

pub fn title(ui: &mut Ui, text: &str) {
    let size = strong(17.0);
    let text = readable(ui, text);
    ui.label(RichText::new(text).font(size).color(Look::of(ui).text));
}

pub fn body(ui: &mut Ui, text: &str) {
    let text = readable(ui, text);
    ui.label(RichText::new(text).line_height(Some(23.0)));
}

/// Something that isn't in our own words.
pub fn plain(ui: &mut Ui, text: &str) {
    let text = readable(ui, text);
    ui.label(text);
}

pub fn quiet(ui: &mut Ui, text: &str) {
    colored(ui, Look::of(ui).muted, text);
}

pub fn small(ui: &mut Ui, text: &str) {
    let color = Look::of(ui).muted;
    let text = readable(ui, text);
    ui.label(
        RichText::new(text)
            .small()
            .color(color)
            .line_height(Some(19.0)),
    );
}

/// Above a field.
pub fn label(ui: &mut Ui, text: &str) {
    let color = Look::of(ui).muted;
    ui.label(RichText::new(text).size(13.5).color(color));
}

pub fn problem(ui: &mut Ui, text: &str) {
    let color = Look::of(ui).danger_text;
    ui.label(RichText::new(text).size(14.0).color(color));
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The one thing that most people want to do here.
    Main,
    Quiet,
    Danger,
}

pub fn button(ui: &mut Ui, kind: Kind, text: &str) -> Response {
    button_with(ui, kind, text, None)
}

/// A button that is as wide as there is room.
pub fn wide_button(ui: &mut Ui, kind: Kind, text: &str) -> Response {
    let width = ui.available_width();
    button_with(ui, kind, text, Some(width))
}

fn button_with(ui: &mut Ui, kind: Kind, text: &str, width: Option<f32>) -> Response {
    let look = Look::of(ui);
    let ink = if kind == Kind::Quiet {
        look.text
    } else {
        Color32::WHITE
    };
    // Long names take several lines, and are never cut off.
    let room = width.map_or(f32::INFINITY, |width| width - 32.0);
    let shown = readable(ui, text).into_owned();
    let galley = ui
        .painter()
        .layout(shown, strong(14.5), Color32::PLACEHOLDER, room);
    let width = width.unwrap_or(galley.size().x + 36.0).max(72.0);
    let height = (galley.size().y + 18.0).max(38.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let hovered = motion::follow(
        ui,
        response.id,
        f32::from(response.hovered()),
        motion::HOVER,
    );
    let (fill, hovered_fill) = match kind {
        Kind::Main => (look.accent, look.accent_hovered),
        Kind::Quiet => (look.quiet, look.quiet_hovered),
        Kind::Danger => (look.danger, look.danger.gamma_multiply(0.85)),
    };
    let fill = fill.lerp_to_gamma(hovered_fill, hovered);
    let is_down = response.is_pointer_button_down_on();
    let shape = rect.shrink(if is_down { 1.0 } else { 0.0 });
    let at = rect.center() - galley.size() / 2.0;
    let painter = ui.painter();
    // egui makes everything paler that can't be used, and white on that couldn't be read.
    let kind = if ui.is_enabled() { kind } else { Kind::Quiet };
    // It takes a moment until a question can be answered. The yes fills up during that time.
    let ready = motion::ease(motion::ready(ui));
    if kind == Kind::Quiet || ready < 1.0 {
        painter.rect_filled(
            shape,
            ROUND,
            look.quiet.lerp_to_gamma(look.quiet_hovered, hovered),
        );
        let edge = Stroke::new(1.0, look.line);
        painter.rect_stroke(shape, ROUND, edge, StrokeKind::Inside);
        painter.galley(at, galley.clone(), look.text);
    }
    if kind != Kind::Quiet {
        let mut filled = shape;
        filled.set_width(shape.width() * ready);
        let painter = painter.with_clip_rect(filled.intersect(painter.clip_rect()));
        painter.rect_filled(shape, ROUND, fill);
        painter.galley(at, galley, ink);
    }
    focus_ring(ui, rect, &response, ROUND);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::accesskit::Role::Button, ui.is_enabled(), text)
    });
    response
}

/// The last field for secrets that had the keyboard. It says so itself, also while another window is
/// in front.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LastField(pub egui::Id);

/// Whether the Tab key was pressed while nothing had the keyboard. The view says so in each pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct IsFirstTab(pub bool);

/// For the no of a question: the Tab key comes here first, wherever the button is, and goes on from
/// here. Tab and Enter may be meant for something else, and must not be a yes.
pub fn first_stop(button: Response) -> Response {
    let context = &button.ctx;
    if context.data(|data| data.get_temp(egui::Id::NULL)) == Some(IsFirstTab(true)) {
        button.request_focus();
        // Another button may show that it has the keyboard.
        context.request_repaint();
    }
    button
}

/// Scrolls to what has just got the keyboard. A question begins at its top, wherever its field is.
pub fn keep_in_view(ui: &Ui, response: &Response) {
    if response.gained_focus() && motion::ready(ui) >= 1.0 {
        response.scroll_to_me(None);
    }
}

/// Shows where the keyboard is.
pub fn focus_ring(ui: &Ui, rect: Rect, response: &Response, round: u8) {
    keep_in_view(ui, response);
    if response.has_focus() {
        let stroke = Stroke::new(2.0, Look::of(ui).accent_text);
        ui.painter()
            .rect_stroke(rect.expand(3.0), round + 3, stroke, StrokeKind::Inside);
    }
}

/// A button without a box, for things that matter less.
pub fn link(ui: &mut Ui, text: &str) -> Response {
    link_with(ui, None, text)
}

/// The same with a picture before it.
pub fn icon_link(ui: &mut Ui, icon: Icon, text: &str) -> Response {
    link_with(ui, Some(icon), text)
}

fn link_with(ui: &mut Ui, picture: Option<Icon>, text: &str) -> Response {
    let look = Look::of(ui);
    let galley = (ui.painter()).layout_no_wrap(text.into(), strong(14.0), Color32::PLACEHOLDER);
    let left = if picture.is_some() { 24.0 } else { 0.0 };
    let size = galley.size() + vec2(left, 8.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    // The text is in line with everything above it.
    let around = rect.expand2(vec2(7.0, 0.0));
    let hovered = f32::from(response.hovered());
    let hovered = motion::follow(ui, response.id, hovered, motion::HOVER);
    let ground = look.quiet_hovered.gamma_multiply(hovered);
    ui.painter().rect_filled(around, 6.0, ground);
    let ink = look.muted.lerp_to_gamma(look.text, 0.45 + 0.55 * hovered);
    if let Some(picture) = picture {
        let at = rect.left_center() + vec2(8.0, 0.0);
        icon(ui.painter(), picture, at, 16.0, ink);
    }
    let at = pos2(rect.left() + left, rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(at, galley, ink);
    focus_ring(ui, around, &response, 6);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::accesskit::Role::Button, ui.is_enabled(), text)
    });
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn card<R>(ui: &mut Ui, contents: impl FnOnce(&mut Ui) -> R) -> R {
    let look = Look::of(ui);
    Frame::new()
        .fill(look.card)
        .stroke(Stroke::new(1.0, look.line))
        .corner_radius(12)
        .inner_margin(Margin::symmetric(20, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui)
        })
        .inner
}

/// Between two lines of a card.
pub fn divide(ui: &mut Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 13.0), Sense::hover());
    let edge = Stroke::new(1.0, Look::of(ui).line);
    ui.painter().hline(rect.x_range(), rect.center().y, edge);
}

/// One line of a card: a name, what it names, and what can be done with that.
pub fn named(
    ui: &mut Ui,
    name: &str,
    actions: impl FnOnce(&mut Ui),
    contents: impl FnOnce(&mut Ui),
) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let width = NAMES.min(ui.available_width() / 3.0);
        ui.allocate_ui_with_layout(vec2(width, 26.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(width);
            ui.add_space(4.0);
            label(ui, name);
        });
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            actions(ui);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing = Vec2::splat(4.0);
                ui.add_space(3.0);
                contents(ui);
            });
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warning,
    Problem,
}

/// A colored box with something that the person shouldn't miss.
pub fn note(ui: &mut Ui, tone: Tone, text: &str) {
    note_with(ui, tone, |ui, color| colored(ui, color, text));
}

/// What went wrong, if anything did, above the rest of a screen.
pub fn problem_note(ui: &mut Ui, problem: Option<&str>) {
    if let Some(problem) = problem {
        note(ui, Tone::Problem, problem);
        ui.add_space(NEAR);
    }
}

/// A paragraph in the color that [`note_with`] gives.
pub fn colored(ui: &mut Ui, color: Color32, text: &str) {
    let text = readable(ui, text);
    ui.label(RichText::new(text).color(color).line_height(Some(22.0)));
}

pub fn note_with(ui: &mut Ui, tone: Tone, contents: impl FnOnce(&mut Ui, Color32)) {
    let look = Look::of(ui);
    let (fill, color) = match tone {
        Tone::Good => (look.good_fill, look.good_text),
        Tone::Warning => (look.warning_fill, look.warning_text),
        Tone::Problem => (look.problem_fill, look.danger_text),
    };
    Frame::new()
        .fill(fill)
        .corner_radius(ROUND)
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui, color);
        });
}

pub fn badge(ui: &mut Ui, tone: Tone, text: &str) {
    let look = Look::of(ui);
    let (fill, color) = match tone {
        Tone::Good => (look.good_fill, look.good_text),
        _ => (look.warning_fill, look.warning_text),
    };
    Frame::new()
        .fill(fill)
        .corner_radius(6)
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(13.0).color(color))
        });
}

pub fn checkbox(ui: &mut Ui, is_on: &mut bool, text: &str) -> Response {
    let response = ui.checkbox(is_on, RichText::new(text).line_height(Some(22.0)));
    focus_ring(ui, response.rect, &response, 5);
    response
}

/// Two or three choices in a row.
pub fn choice<T: PartialEq + Copy>(ui: &mut Ui, chosen: &mut T, all: &[(T, &str)]) {
    let look = Look::of(ui);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (value, text) in all {
            let is_chosen = chosen == value;
            let ink = if is_chosen {
                look.accent_text
            } else {
                look.muted
            };
            let galley =
                (ui.painter()).layout_no_wrap((*text).into(), FontId::proportional(14.0), ink);
            let size = galley.size() + vec2(20.0, 12.0);
            let (rect, response) = ui.allocate_exact_size(size, Sense::click());
            let edge = if is_chosen {
                look.accent_text
            } else {
                look.line
            };
            let fill = if response.hovered() {
                look.quiet_hovered
            } else {
                look.quiet
            };
            ui.painter().rect_filled(rect, 8, fill);
            ui.painter()
                .rect_stroke(rect, 8, Stroke::new(1.0, edge), StrokeKind::Inside);
            ui.painter()
                .galley(rect.center() - galley.size() / 2.0, galley, ink);
            focus_ring(ui, rect, &response, 8);
            response.widget_info(|| {
                let role = egui::accesskit::Role::RadioButton;
                egui::WidgetInfo::selected(role, ui.is_enabled(), is_chosen, *text)
            });
            if response.clicked() {
                *chosen = *value;
            }
        }
    });
}

/// A field for something that isn't secret.
pub fn text_field(ui: &mut Ui, name: &str, text: &mut String, hint: &str) -> Response {
    label(ui, name);
    let edit = TextEdit::singleline(text).hint_text(hint);
    let response = edit_field(ui, name, edit, 14);
    if let Cow::Owned(codes) = readable(ui, text) {
        let text = format!("This field can't draw some of its letters. With their codes: {codes}");
        small(ui, &text);
    }
    response
}

/// `left` is where the text begins.
pub fn edit_field(ui: &mut Ui, name: &str, edit: TextEdit<'_>, left: i8) -> Response {
    let below = ui.painter().add(Shape::Noop);
    let look = Look::of(ui);
    let edit = edit
        .id(ui.make_persistent_id(name))
        .frame(Frame::new().inner_margin(Margin {
            left,
            right: 14,
            top: 11,
            bottom: 11,
        }))
        .desired_width(ui.available_width());
    let output = edit.show(ui);
    let response = output.response.response;
    keep_in_view(ui, &response);
    let has_focus = response.has_focus();
    let id = response.id.with("caret");
    let mut glide = ui
        .data_mut(|data| data.remove_temp::<Option<Glide>>(id))
        .flatten();
    let is_in_front = ui.input(|input| input.focused);
    if let Some(range) = output.cursor_range.filter(|_| has_focus && is_in_front) {
        let at = output.galley.pos_from_cursor(range.primary).center();
        let at = output.galley_pos + (at - output.galley.rect.left_top());
        // Not only where the text is: it comes from further right after deleting.
        let painter = ui.painter_at(response.rect.shrink(2.0));
        caret(ui, &painter, response.rect.min, at, &mut glide);
        ui.data_mut(|data| data.insert_temp(id, glide));
    }
    ui.painter()
        .set(below, field_shape(look, response.rect, has_focus, false));
    response.accessible_name(name)
}

/// Keeps up with somebody who types fast. The caret on web pages is as quick, in
/// `vendor/servo-layout/display_list/caret.rs`.
const CARET_PULL: f32 = 90.0;

/// Shows where the next letter goes, in a field that begins at `field`. It glides there within the
/// field, and moves along with it at once.
pub fn caret(ui: &Ui, painter: &Painter, field: Pos2, at: Pos2, glide: &mut Option<Glide>) {
    let to = at - field;
    let to = glide
        .get_or_insert(Glide::resting(to, CARET_PULL))
        .follow(ui, to);
    let scale = painter.pixels_per_point();
    let size = vec2((1.5 * scale).round().max(1.0) / scale, 20.0);
    let rect = Rect::from_center_size(at, size).round_to_pixels(scale);
    // Fits the pixels in its place, and goes smoothly between them on its way. egui would move a thin
    // rectangle from pixel to pixel.
    let rect = rect.translate(field + to - at);
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    let color = Look::of(ui).accent_text;
    painter.add(Shape::convex_polygon(corners.into(), color, Stroke::NONE));
}

pub fn field_frame(ui: &Ui, rect: Rect, has_focus: bool, has_problem: bool) {
    let shape = field_shape(Look::of(ui), rect, has_focus, has_problem);
    ui.painter().add(shape);
}

fn field_shape(look: &Look, rect: Rect, has_focus: bool, has_problem: bool) -> Shape {
    let stroke = if has_problem {
        Stroke::new(1.5, look.danger_text)
    } else if has_focus {
        Stroke::new(2.0, look.accent_text)
    } else {
        Stroke::new(1.0, look.line)
    };
    let round = CornerRadius::same(ROUND);
    RectShape::new(rect, round, look.quiet, stroke, StrokeKind::Inside).into()
}

/// How far apart the letters of a secret are.
pub fn secret_width(painter: &Painter) -> f32 {
    painter.fonts_mut(|fonts| fonts.glyph_width(&SECRET_FONT, '0'))
}

/// What stands below a letter of a secret, as some of the others look just like something on an English
/// keyboard, or like each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mark {
    None,
    /// Also below codes.
    Line,
    /// For Cyrillic.
    TwoLines,
    /// One below and one above, for Greek.
    AboveToo,
}

/// What to draw for a secret, so that no two of them give the same picture: itself for what is on a
/// common keyboard, and a code for everything else. `has_lines` is for notes, where line breaks are
/// nothing special and spaces at the end don't matter.
pub fn secret_signs(
    painter: &Painter,
    secret: &str,
    has_lines: bool,
) -> impl Iterator<Item = (char, Mark)> {
    let start = secret.len() - secret.trim_start_matches(' ').len();
    let end = secret.trim_end_matches(' ').len();
    secret.char_indices().flat_map(move |(at, letter)| {
        let mark = match letter {
            '\r' if has_lines => return Vec::new(),
            '\n' if has_lines => Some(Mark::None),
            // Nobody would see these, and others are gaps. A real dot has a line.
            ' ' if !has_lines && !(start..end).contains(&at) => return vec![('·', Mark::None)],
            ' '..='~' => Some(Mark::None),
            // An invisible hyphen, and what looks like the Ð of Iceland.
            '\u{ad}' | 'Đ' => None,
            '¡'..='ſ' | 'Ș'..='ț' | 'Ạ'..='ỹ' | '€' => Some(Mark::Line),
            'Ά'..='ώ' => Some(Mark::AboveToo),
            'Ѐ'..='џ' | 'Ґ'..='һ' | 'Ә' | 'ә' | 'Ө' | 'ө' => Some(Mark::TwoLines),
            _ => None,
        };
        let has_picture = |_: &Mark| {
            letter == '\n' || painter.fonts_mut(|fonts| fonts.has_glyph(&SECRET_FONT, letter))
        };
        if let Some(mark) = mark.filter(has_picture) {
            return vec![(letter, mark)];
        }
        let code = format!("[U+{:04X}]", u32::from(letter));
        code.chars().map(|sign| (sign, Mark::Line)).collect()
    })
}

/// Draws one of [`secret_signs`]. egui keeps texts that it has laid out for a while, so it never gets
/// more than one letter at a time, and nobody finds the whole secret there.
pub fn secret_sign(painter: &Painter, at: Pos2, (sign, mark): (char, Mark), look: &Look) {
    secret_letter(painter, at, sign, look);
    let lines: &[f32] = match mark {
        Mark::None => &[],
        Mark::Line => &[9.0],
        Mark::TwoLines => &[9.0, 11.0],
        Mark::AboveToo => &[9.0, -10.0],
    };
    for down in lines {
        let ends = [
            at + vec2(0.0, *down),
            at + vec2(secret_width(painter), *down),
        ];
        painter.line_segment(ends, Stroke::new(1.0, look.text));
    }
}

/// For words that only have simple letters.
pub fn secret_letter(painter: &Painter, at: Pos2, letter: char, look: &Look) {
    add_secrets(painter.ctx(), 1);
    let color = if letter.is_ascii_digit() {
        look.accent_text
    } else if letter.is_alphabetic() {
        look.text
    } else {
        look.good_text
    };
    let galley = painter.layout_no_wrap(letter.into(), SECRET_FONT, Color32::PLACEHOLDER);
    painter.galley(at - vec2(0.0, galley.size().y / 2.0), galley, color);
}

/// How many letters of secrets are in the picture that is worked out now.
#[derive(Clone, Copy, Default)]
pub struct Secrets(pub usize);

pub fn add_secrets(context: &egui::Context, count: usize) {
    context.data_mut(|data| data.get_temp_mut_or_default::<Secrets>(egui::Id::NULL).0 += count);
}

#[derive(Clone, Copy, Default)]
pub struct HasLostSecrets;

/// Something secret isn't in the picture any more, even if there are as many letters as before.
pub fn lose_secrets(context: &egui::Context) {
    context.data_mut(|data| data.insert_temp(egui::Id::NULL, HasLostSecrets));
}

/// How high a line of a shown secret is.
pub const SECRET_LINE: f32 = 24.0;

/// How far apart the pins are that stand for a hidden secret.
pub const PIN: f32 = 10.0;

/// One of the pins that stand for a hidden secret, as in a lock. `down` is 0 if it's in its place,
/// and 1 if it's still far above it and can't be seen.
pub fn pin(painter: &Painter, center: Pos2, down: f32, color: Color32) {
    if down < 1.0 {
        let rect = Rect::from_center_size(center, vec2(4.0, 13.0));
        let rect = rect.round_to_pixels(painter.pixels_per_point());
        // From here on it goes smoothly between the pixels.
        let rect = rect.translate(vec2(0.0, -9.0 * down));
        let shape = RectShape::filled(rect, 2, color.gamma_multiply(1.0 - down));
        painter.add(shape.with_round_to_pixels(false));
    }
}

/// Shows a secret on as many lines as it takes, or pins in its place. Screen readers get only `name`,
/// because every other program can ask for what they get. `part` is how far it has appeared. See
/// [`secret_signs`] for `has_lines`.
pub fn secret_text(ui: &mut Ui, name: &str, secret: Option<&str>, has_lines: bool, part: f32) {
    let look = Look::of(ui);
    let step = secret_width(ui.painter());
    let width = ui.available_width();
    let columns = ((width / step) as usize).max(1);
    let (mut column, mut row) = (0, 0);
    let mut places = Vec::new();
    for sign in secret_signs(ui.painter(), secret.unwrap_or_default(), has_lines) {
        let is_end = sign.0 == '\n';
        if is_end || column == columns {
            (column, row) = (0, row + 1);
        }
        if !is_end {
            places.push((column, row, sign));
            column += 1;
        }
    }
    let height = (row + 1) as f32 * SECRET_LINE;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter();
    // Always the same number of pins, so that nobody learns the length. They leave upwards, one after
    // the other, and the letters come after them.
    for place in 0..10 {
        let start = place as f32 * 0.04;
        let gone = if secret.is_some() {
            motion::ease(motion::step(part, start, start + 0.3))
        } else {
            0.0
        };
        let at = rect.left_top() + vec2(2.0 + place as f32 * PIN, 12.0);
        pin(painter, at, gone, look.text);
    }
    for (column, row, sign) in places {
        let start = 0.15 + 0.45 * (column as f32 / columns.min(40) as f32).min(1.0);
        let shown = motion::ease(motion::step(part, start, start + 0.4));
        let at = rect.min + vec2(column as f32 * step, (row as f32 + 0.5) * SECRET_LINE);
        let mut painter = painter.clone();
        painter.multiply_opacity(shown);
        secret_sign(&painter, at + vec2(0.0, 7.0 * (1.0 - shown)), sign, look);
    }
    response.widget_info(|| {
        let state = if secret.is_some() {
            "on the screen, not read aloud"
        } else {
            "hidden"
        };
        egui::WidgetInfo::labeled(
            egui::accesskit::Role::Label,
            true,
            format!("{name}: {state}"),
        )
    });
}

/// A line that gets shorter until the secret above it hides by itself.
pub fn time_left(ui: &mut Ui, part: f32) {
    let look = Look::of(ui);
    let width = ui.available_width().min(200.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 3.0), Sense::hover());
    ui.painter().rect_filled(rect, 1.5, look.quiet_hovered);
    let left = rect.with_max_x(rect.left() + width * part);
    ui.painter().rect_filled(left, 1.5, look.accent);
    // Slow enough to cost nothing.
    let often = if motion::is_still(ui) { 1000 } else { 100 };
    ui.request_repaint_after(std::time::Duration::from_millis(often));
}

/// The first letter of a name, on a tile.
pub fn letter_mark(ui: &Ui, center: Pos2, size: f32, name: &str) {
    let look = Look::of(ui);
    let letter = name.chars().find(|letter| letter.is_alphanumeric());
    let has_picture =
        |letter: &char| ui.fonts_mut(|fonts| fonts.has_glyph(&FontId::default(), *letter));
    let letter = letter.filter(has_picture);
    let letter = letter.map_or_else(|| "?".into(), |letter| letter.to_uppercase().to_string());
    tile(ui, center, size);
    let font = strong(size * 0.44);
    (ui.painter()).text(center, Align2::CENTER_CENTER, letter, font, look.text);
}

/// The same with a picture.
pub fn icon_mark(ui: &Ui, center: Pos2, size: f32, which: Icon) {
    tile(ui, center, size);
    let ink = Look::of(ui).accent_text;
    icon(ui.painter(), which, center, size * 0.46, ink);
}

fn tile(ui: &Ui, center: Pos2, size: f32) {
    let look = Look::of(ui);
    let rect = Rect::from_center_size(center, Vec2::splat(size));
    let round = size * 0.25;
    ui.painter().rect_filled(rect, round, look.card);
    let edge = Stroke::new(1.0, look.line);
    (ui.painter()).rect_stroke(rect, round, edge, StrokeKind::Inside);
}

#[derive(Clone, Copy)]
pub enum Icon {
    Search,
    Lock,
    Key,
    Check,
    Warning,
    File,
    Plus,
    Back,
    /// For the settings.
    Nut,
}

/// Drawn with lines, because the letters of our fonts have no such signs.
pub fn icon(painter: &Painter, icon: Icon, center: Pos2, size: f32, color: Color32) {
    let at = |x: f32, y: f32| center + vec2(x, y) * size / 2.0;
    let stroke = pen(size, color);
    let line = |points: &[(f32, f32)]| {
        let points = points.iter().map(|(x, y)| at(*x, *y)).collect();
        painter.line(points, stroke);
    };
    match icon {
        Icon::Search => {
            painter.circle_stroke(at(-0.2, -0.2), size * 0.34, stroke);
            line(&[(0.32, 0.32), (0.9, 0.9)]);
        }
        Icon::Lock => {
            let body = Rect::from_min_max(at(-0.7, -0.1), at(0.7, 0.9));
            painter.rect_filled(body, size * 0.1, color);
            line(&[
                (-0.42, -0.1),
                (-0.42, -0.5),
                (-0.3, -0.75),
                (0.0, -0.88),
                (0.3, -0.75),
                (0.42, -0.5),
                (0.42, -0.1),
            ]);
        }
        Icon::Key => {
            painter.circle_stroke(at(-0.45, 0.0), size * 0.22, stroke);
            line(&[(0.0, 0.0), (0.95, 0.0), (0.95, 0.38)]);
            line(&[(0.58, 0.0), (0.58, 0.3)]);
        }
        Icon::Check => check(painter, center, size, 1.0, color),
        Icon::Warning => {
            line(&[
                (0.0, -0.85),
                (0.95, 0.8),
                (-0.95, 0.8),
                (0.0, -0.85),
                (0.1, -0.68),
            ]);
            line(&[(0.0, -0.25), (0.0, 0.25)]);
            painter.circle_filled(at(0.0, 0.52), size * 0.06, color);
        }
        Icon::Plus => {
            line(&[(0.0, -0.7), (0.0, 0.7)]);
            line(&[(-0.7, 0.0), (0.7, 0.0)]);
        }
        Icon::Back => line(&[(0.3, -0.65), (-0.35, 0.0), (0.3, 0.65)]),
        Icon::Nut => {
            let corners = hexagon(center, size * 0.46).collect();
            painter.add(Shape::closed_line(corners, stroke));
            painter.circle_stroke(center, size * 0.17, stroke);
        }
        Icon::File => {
            line(&[
                (0.2, -0.9),
                (-0.65, -0.9),
                (-0.65, 0.9),
                (0.65, 0.9),
                (0.65, -0.45),
                (0.2, -0.9),
                (0.2, -0.45),
                (0.65, -0.45),
            ]);
        }
    }
}

/// What an icon of this size is drawn with.
fn pen(size: f32, color: Color32) -> Stroke {
    Stroke::new((size / 12.0).clamp(1.5, 2.5), color)
}

fn hexagon(center: Pos2, size: f32) -> impl Iterator<Item = Pos2> {
    (0..6_u8).map(move |corner| {
        let angle = f32::from(corner) * std::f32::consts::FRAC_PI_3;
        center + vec2(angle.cos(), angle.sin()) * size
    })
}

/// A check mark that is drawn like by hand.
pub fn check(painter: &Painter, center: Pos2, size: f32, drawn: f32, color: Color32) {
    let at = |x: f32, y: f32| center + vec2(x, y) * size / 2.0;
    let (start, corner, end) = (at(-0.7, 0.05), at(-0.2, 0.55), at(0.75, -0.55));
    let drawn = motion::ease(drawn);
    let short = motion::step(drawn, 0.0, 0.35);
    let mut points = vec![start, start.lerp(corner, short)];
    if drawn > 0.35 {
        points.push(corner.lerp(end, motion::step(drawn, 0.35, 1.0)));
    }
    if drawn > 0.0 {
        let stroke = pen(size, color);
        painter.line(points, stroke);
    }
}

/// Covers everything except a circle, with the edge of a lock around it.
pub fn iris(painter: &Painter, all: Rect, center: Pos2, radius: f32, look: &Look) {
    const SIDES: u32 = 96;
    let far = (all.width() + all.height()) * 1.1;
    let mut mesh = egui::Mesh::default();
    for side in 0..=SIDES {
        let angle = side as f32 / SIDES as f32 * std::f32::consts::TAU;
        let along = vec2(angle.cos(), angle.sin());
        mesh.colored_vertex(center + along * radius, look.page);
        mesh.colored_vertex(center + along * far, look.page);
        if side > 0 {
            let last = side * 2;
            mesh.add_triangle(last - 2, last - 1, last);
            mesh.add_triangle(last - 1, last, last + 1);
        }
    }
    painter.add(mesh);
    let edge = Stroke::new(RIM, look.iron);
    painter.circle_stroke(center, radius + RIM / 2.0, edge);
}

/// How thick that edge is.
pub const RIM: f32 = 6.0;

/// An icon at the top of a screen that has only one thing to say.
pub fn big_icon(ui: &mut Ui, which: Icon) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(52.0), Sense::hover());
    icon_mark(ui, rect.center(), 52.0, which);
}

/// Pins that go up and down while the vault works.
pub fn working(ui: &mut Ui, seconds: f64) {
    let look = Look::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(96.0, 56.0), Sense::hover());
    let is_still = motion::is_still(ui);
    let painter = ui.painter();
    for place in 0..5_u8 {
        let x = rect.center().x + (f32::from(place) - 2.0) * 14.0;
        let wave = (seconds * 5.0 - f64::from(place) * 0.7).sin() as f32;
        let up = if is_still { 0.0 } else { (wave + 1.0) * 7.0 };
        let below = Rect::from_center_size(pos2(x, rect.center().y + 6.0 - up), vec2(6.0, 18.0));
        painter.rect_filled(below, 3.0, look.accent);
        let above = Rect::from_min_max(pos2(x - 3.0, rect.top()), pos2(x + 3.0, below.top() - 4.0));
        painter.rect_filled(above, 3.0, look.iron);
    }
}

/// Room for a lock, and the lock.
pub fn lock_mark(ui: &mut Ui, size: f32, turned: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    lock(
        ui.painter(),
        rect.center(),
        size / 2.0,
        turned,
        Look::of(ui),
    );
}

/// The front of a lock. `turned` is 0 if it's locked and 1 if it's open.
pub fn lock(painter: &Painter, center: Pos2, radius: f32, turned: f32, look: &Look) {
    painter.circle_filled(center, radius, look.iron);
    painter.circle_filled(center, radius * 0.82, look.card);
    painter.circle_filled(center, radius * 0.68, look.quiet_hovered);
    let angle = turned * std::f32::consts::FRAC_PI_2;
    let along = vec2(-angle.sin(), angle.cos());
    let ink = look.text.lerp_to_gamma(look.accent, turned);
    let head = center - along * radius * 0.17;
    painter.circle_filled(head, radius * 0.19, ink);
    let end = center + along * radius * 0.36;
    painter.line_segment([head, end], Stroke::new(radius * 0.17, ink));
    painter.circle_filled(end, radius * 0.085, ink);
}

/// How long the key takes in seconds.
pub const KEY_TURNS: f32 = 1.6;
/// How high the pins are cut, from the tip of the key to its bow.
const CUTS: [f32; 5] = [0.45, 0.9, 0.25, 0.7, 0.4];
/// How deep the lowest cut would be.
const DEEP: f32 = 18.0;
/// From the edge of the plug down to where the back of the key is.
const PLUG_ABOVE_KEY: f32 = 22.0;

/// Where a pin is, counted from the front of the lock.
fn pin_x(place: usize) -> f32 {
    58.0 * (place + 1) as f32
}

/// How far below the back of the key a pin stands on it.
fn cut_depth(cut: f32) -> f32 {
    DEEP * (1.0 - cut)
}

/// Long enough to end at the edge of the plug once the key is in.
fn pin_length(cut: f32) -> f32 {
    PLUG_ABOVE_KEY + cut_depth(cut) - 1.0
}

/// The upper edge of a key that is all the way in, from its tip to its bow. Counted from the front
/// of the lock, and down from the back of the key.
fn key_edge() -> Vec<Pos2> {
    let tip = pin_x(CUTS.len() - 1) + 34.0;
    let mut edge = vec![pos2(tip, DEEP + 4.0), pos2(tip - 16.0, 2.0)];
    for (place, cut) in CUTS.iter().enumerate().rev() {
        let (x, y) = (pin_x(place), cut_depth(*cut));
        edge.extend([pos2(x + 7.0, y), pos2(x - 7.0, y), pos2(x - 29.0, 0.0)]);
    }
    edge.push(pos2(-40.0, 0.0));
    edge
}

/// How far down a pin gets there. In front of the tip, it falls as far as it can.
fn height_at(edge: &[Pos2], x: f32) -> f32 {
    let pair = (edge.windows(2)).find(|pair| x <= pair[0].x && x >= pair[1].x);
    pair.map_or(DEEP + 4.0, |pair| {
        egui::remap(x, pair[1].x..=pair[0].x, pair[1].y..=pair[0].y)
    })
}

/// A lock from the side. The key comes in and lifts the pins until each of them ends where the plug
/// does, and then nothing holds the plug any more.
pub fn cutaway(ui: &mut Ui, part: f32) {
    let look = Look::when(true);
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 176.0), Sense::hover());
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    painter.rect_filled(rect, 12.0, look.side);
    let steel = rgb(0x3a4144);
    let body = Rect::from_min_size(
        pos2(rect.right() - 372.0, rect.top() + 24.0),
        vec2(420.0, 128.0),
    );
    painter.rect_filled(body, 10.0, look.quiet);
    let shear = body.top() + 66.0;
    let plug = Rect::from_min_max(
        pos2(body.left(), shear),
        pos2(body.right(), body.bottom() - 14.0),
    );
    painter.rect_filled(plug, 0.0, steel);

    let inside = motion::heavy(motion::step(part, 0.0, 0.62));
    let free = motion::ease(motion::step(part, 0.66, 1.0));
    let blade_top = plug.top() + PLUG_ABOVE_KEY;
    // How far the key still is from being all the way in.
    let away = -340.0 * (1.0 - inside);
    let edge = key_edge();
    let key = vec2(body.left() + away, blade_top);
    // One piece, so that no seams can be seen.
    let mut blade = egui::Mesh::default();
    let bottom = blade_top + DEEP + 10.0;
    for (place, point) in edge.iter().enumerate() {
        let point = *point + key;
        blade.colored_vertex(point, look.accent);
        blade.colored_vertex(pos2(point.x, bottom), look.accent);
        if place > 0 {
            let last = 2 * place as u32;
            blade.add_triangle(last - 2, last - 1, last);
            blade.add_triangle(last - 1, last, last + 1);
        }
    }
    painter.add(blade);
    let top = edge.iter().map(|point| *point + key);
    painter.line(top.collect(), Stroke::new(1.0, look.accent));
    let bow = pos2(body.left() - 74.0 + away, blade_top + 14.0);
    let corners = hexagon(bow, 42.0).collect();
    painter.add(Shape::convex_polygon(corners, look.accent, Stroke::NONE));
    painter.circle_filled(bow, 15.0, look.side);

    for (place, cut) in CUTS.iter().enumerate() {
        let x = body.left() + pin_x(place);
        let hole = Rect::from_min_max(pos2(x - 9.0, body.top() + 10.0), pos2(x + 9.0, blade_top));
        painter.rect_filled(hole, 0.0, look.side);
        let foot = blade_top + height_at(&edge, pin_x(place) - away);
        let top = foot - pin_length(*cut);
        let lower = Rect::from_min_max(pos2(x - 7.0, top), pos2(x + 7.0, foot));
        painter.rect_filled(lower, 3.0, look.accent_text);
        let upper = Rect::from_min_max(
            pos2(x - 7.0, lower.top() - 2.0 - 20.0),
            pos2(x + 7.0, lower.top() - 2.0),
        );
        painter.rect_filled(upper, 3.0, look.muted);
        let (top, end) = (hole.top() + 2.0, upper.top() - 1.0);
        let spring = (0..=8).map(|turn| {
            let side = if turn % 2 == 0 { -5.0 } else { 5.0 };
            pos2(x + side, top + (end - top) * turn as f32 / 8.0)
        });
        painter.line(spring.collect(), Stroke::new(1.5, look.iron));
    }
    // Nothing is in the way any more.
    let line = Stroke::new(2.0, look.text.gamma_multiply(free));
    let from = pos2(body.left(), shear);
    painter.line_segment([from, from + vec2(body.width() * free, 0.0)], line);
}

/// A column in the middle of the page, which scrolls if there isn't enough room.
pub fn page<R>(ui: &mut Ui, name: &str, width: f32, contents: impl FnOnce(&mut Ui) -> R) -> R {
    page_at(ui, name, width, None, contents)
}

/// The same, scrolled to `scrolled`. egui forgets that whenever a secret leaves the screen.
pub fn page_at<R>(
    ui: &mut Ui,
    name: &str,
    width: f32,
    scrolled: Option<&mut f32>,
    contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let mut area = egui::ScrollArea::vertical().id_salt(name);
    if let Some(scrolled) = &scrolled {
        area = area.vertical_scroll_offset(**scrolled);
    }
    let shown = area.auto_shrink(false).show(ui, |ui| {
        let all = ui.available_width();
        let width = width.min(all - 2.0 * FAR);
        let top = ui.cursor().top() + FAR;
        let left = ui.min_rect().left() + (all - width) / 2.0;
        let rect = Rect::from_min_size(pos2(left, top), vec2(width, f32::INFINITY));
        let layout = Layout::top_down(Align::Min);
        let builder = egui::UiBuilder::new().max_rect(rect).layout(layout);
        let result = ui.scope_builder(builder, contents);
        ui.advance_cursor_after_rect(result.response.rect);
        ui.add_space(FAR);
        result.inner
    });
    if let Some(scrolled) = scrolled {
        *scrolled = shown.state.clamped_offset().y;
    }
    shown.inner
}

/// The buttons at the end of a page or card, the main one first.
pub fn buttons<R>(ui: &mut Ui, contents: impl FnOnce(&mut Ui) -> R) -> R {
    ui.add_space(NEAR);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        contents(ui)
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_and_unknown_names_can_be_told_apart() {
        let mut output = egui::Context::default().run_ui(egui::RawInput::default(), |ui| {
            assert_eq!(readable(ui, "Zoë, Жанна “…”"), "Zoë, Жанна “…”");
            assert_eq!(
                readable(ui, "a\u{5f20}\u{4f1f} \u{674e}"),
                "a[U+5F20 U+4F1F] [U+674E]"
            );
            let font = FontId::proportional(15.5);
            assert_eq!(shorten(ui, "bank.test", &font, 200.0), "bank.test");
            let long = "accounts.bank.test.".repeat(9) + "evil.test";
            let short = shorten(ui, &long, &font, 200.0);
            assert!(short.starts_with("accounts.b") && short.ends_with(".evil.test"));
            assert!(short.contains('…'));
            for width in [0.0, 1.0, 20.0] {
                assert!(shorten(ui, &long, &font, width).chars().count() < 5);
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn only_the_key_lifts_every_pin_to_the_edge_of_the_plug() {
        let edge = key_edge();
        let gaps = |away: f32| {
            let pins = CUTS.iter().enumerate();
            pins.map(|(place, cut)| {
                let foot = height_at(&edge, pin_x(place) - away);
                foot - pin_length(*cut) + PLUG_ABOVE_KEY
            })
            .collect::<Vec<_>>()
        };
        assert!(gaps(0.0).iter().all(|gap| (gap - 1.0).abs() < 0.001));
        assert!(gaps(-340.0).iter().all(|gap| *gap > 5.0));
    }

    /// How WCAG measures the contrast of two colors. 4.5 is enough for text of any size.
    fn contrast(one: Color32, other: Color32) -> f64 {
        let light = |color: Color32| {
            let [r, g, b, _] = color.to_array().map(|channel| {
                let part = f64::from(channel) / 255.0;
                if part <= 0.04045 {
                    part / 12.92
                } else {
                    ((part + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
        };
        let (one, other) = (light(one), light(other));
        one.max(other) / one.min(other)
    }

    #[test]
    fn everything_can_be_read() {
        for look in [&LIGHT, &DARK] {
            let on_white = [look.accent, look.accent_hovered, look.danger];
            let mut pairs: Vec<_> = on_white.map(|fill| (Color32::WHITE, fill)).into();
            for ground in [look.page, look.card, look.quiet] {
                for ink in [
                    look.text,
                    look.muted,
                    look.accent_text,
                    look.danger_text,
                    look.good_text,
                ] {
                    pairs.push((ink, ground));
                }
            }
            pairs.extend([
                (look.text, look.quiet_hovered),
                (look.text, look.selection),
                (look.muted, look.quiet_hovered),
                (look.accent_text, look.quiet_hovered),
                (look.good_text, look.good_fill),
                (look.warning_text, look.warning_fill),
                (look.danger_text, look.problem_fill),
                (look.text, look.side),
                (look.muted, look.side),
                (look.warning_text, look.side),
            ]);
            for (ink, ground) in pairs {
                let contrast = contrast(ink, ground);
                assert!(contrast >= 4.5, "{ink:?} on {ground:?}: {contrast}");
            }
        }
    }

    /// Looks at the pictures in the fonts themselves, so that a new font can't change this unnoticed.
    #[test]
    fn no_two_letters_of_a_secret_have_the_same_picture() {
        let context = egui::Context::default();
        context.set_fonts(fonts());
        let mut output = context.run_ui(egui::RawInput::default(), |_| {});
        output.textures_delta.clear();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            let letters: Vec<_> = ui.fonts_mut(|fonts| {
                let all = fonts.characters(&FontFamily::Monospace);
                all.keys().copied().collect()
            });
            let painter = ui.painter();
            let mut signs: Vec<_> = (letters.iter())
                .map(|letter| secret_signs(painter, &letter.to_string(), false).collect::<Vec<_>>())
                .filter(|signs| signs.len() == 1)
                .flatten()
                .collect();
            assert!(signs.len() > 400);
            // What codes are made of.
            signs.extend(secret_signs(
                painter,
                "\u{10abc}\u{2def3}\u{45678}\u{9fff}",
                false,
            ));
            signs.sort();
            signs.dedup();
            let drawn: Vec<_> = (signs.iter())
                .map(|(sign, _)| {
                    painter.layout_no_wrap((*sign).into(), SECRET_FONT, Color32::WHITE)
                })
                .collect();
            let atlas = ui.fonts_mut(|fonts| fonts.image());
            let width = atlas.width();
            let mut pictures = std::collections::HashMap::new();
            for ((sign, mark), galley) in signs.iter().zip(drawn) {
                let place = galley.rows[0].row.glyphs[0].uv_rect;
                let rows = place.min[1]..place.max[1];
                let row = |y| (place.min[0]..place.max[0]).map(move |x| (x, y));
                let pixels: Vec<_> = (rows.flat_map(row))
                    .map(|(x, y)| atlas.pixels()[usize::from(y) * width + usize::from(x)])
                    .collect();
                let picture = (format!("{:?}", (place.offset, place.size)), pixels, *mark);
                if let Some(other) = pictures.insert(picture, *sign) {
                    panic!("U+{:04X} looks like U+{:04X}", *sign as u32, other as u32);
                }
            }
        });
        output.textures_delta.clear();
    }
}
