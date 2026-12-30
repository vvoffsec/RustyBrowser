//! What the bar shows and how it takes input, without the system's side of it.

use std::collections::HashMap;

use egui::accesskit::Role;
use egui::text_selection::CCursorRange;
use egui::widgets::text_edit::TextEditState;
use egui::{
    Align2, Color32, CornerRadius, Event, FontId, Frame, FullOutput, Id, Key, Margin, Painter,
    PointerButton, Pos2, RawInput, Rect, Response, Sense, Stroke, TextEdit, Ui, UiBuilder, Vec2,
    WidgetInfo, pos2, vec2,
};
use url::Url;

use super::look::{self, Icon, Look};
use super::motion::{self, Glide, IsStill, Tween};
use crate::shown_text::Address;

/// How high the bar is, in points, and the part of it with the tabs.
pub const HEIGHT: f32 = 84.0;
const TABS: f32 = 38.0;
const WIDEST_TAB: f32 = 220.0;
const NARROWEST_TAB: f32 = 88.0;
const BUTTON: f32 = 32.0;
/// In letters. Laying out much more would take long, and a page can have an address of any length.
const LONGEST: usize = 4096;
const FONT: FontId = FontId::proportional(15.0);

/// What the person wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Order {
    Open(String),
    NewTab,
    ShowTab(u64),
    CloseTab(u64),
    Back,
    Forward,
    Reload,
    ShowVault,
}

/// What there is to show.
#[derive(Default)]
pub struct Shown {
    pub tabs: Vec<Tab>,
    /// The number of the tab in front.
    pub front: u64,
    /// Of the page in front. Only the browser process knows this for sure, so it never comes from
    /// what a page says about itself.
    pub address: Option<Url>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub has_vault: bool,
}

pub struct Tab {
    /// No other tab ever has the same one.
    pub number: u64,
    pub name: String,
    pub is_loading: bool,
}

pub struct View {
    pub context: egui::Context,
    pub is_dark: bool,
    /// What the person types. Nothing while the bar shows whose page is in front.
    typed: Option<String>,
    /// The person began to type during a click, for example one on a tab. Its end would take the
    /// keyboard away again.
    typed_in_click: bool,
    is_still: bool,
    /// Which tab was in front the last time, and how wide the bar was.
    front: u64,
    width: f32,
    /// Where each tab begins and how wide it is.
    places: HashMap<u64, Glide>,
    /// The same for the plate behind the tab in front.
    plate: Option<Glide>,
    caret: Option<Glide>,
    /// How far the line has come that shows that a page is loading, and how well it can be seen.
    line: Tween,
    line_ink: Tween,
}

impl View {
    pub fn new(is_dark: bool, is_still: bool) -> Self {
        let context = egui::Context::default();
        context.options_mut(|options| {
            options.zoom_with_keyboard = false;
            // These are pictures, and small ones look like squares unless they fit the pixels.
            options.tessellation_options.prerasterized_discs = false;
        });
        Look::when(is_dark).apply(&context);
        Self {
            context,
            is_dark,
            typed: None,
            typed_in_click: false,
            is_still,
            front: 0,
            width: 0.0,
            places: HashMap::new(),
            plate: None,
            caret: None,
            line: Tween::resting(1.0),
            line_ink: Tween::resting(0.0),
        }
    }

    pub fn set_dark(&mut self, is_dark: bool) {
        self.is_dark = is_dark;
        Look::when(is_dark).apply(&self.context);
    }

    pub fn set_still(&mut self, is_still: bool) {
        self.is_still = is_still;
    }

    /// Whether keys go to the bar. A page can never change that.
    pub fn has_keyboard(&self) -> bool {
        self.typed.is_some() || self.context.memory(|memory| memory.focused().is_some())
    }

    /// Lets the person type an address, with `text` selected, so that it's replaced.
    pub fn edit(&mut self, text: &str) {
        // Half an address would lead somewhere else.
        let text = if text.chars().nth(LONGEST).is_none() {
            text
        } else {
            ""
        };
        let mut state = TextEditState::default();
        // The field shows the place of the caret. The start of a long address says where it leads.
        let mut all = CCursorRange::select_all_str(text);
        std::mem::swap(&mut all.primary, &mut all.secondary);
        state.cursor.set_char_range(Some(all));
        state.store(&self.context, field());
        self.context
            .memory_mut(|memory| memory.request_focus(field()));
        self.typed = Some(text.into());
        self.typed_in_click = self.context.input(|input| input.pointer.any_down());
        self.caret = None;
    }

    /// The page gets the keyboard.
    pub fn leave(&mut self) {
        self.typed = None;
        self.context.memory_mut(|memory| {
            if let Some(focused) = memory.focused() {
                memory.surrender_focus(focused);
            }
        });
    }

    /// Works out the picture once. `input` says how wide the bar is.
    pub fn show(&mut self, mut input: RawInput, shown: &Shown) -> (FullOutput, Vec<Order>) {
        let width = input.screen_rect.map_or(0.0, |rect| rect.width());
        let all = Rect::from_min_size(Pos2::ZERO, vec2(width, HEIGHT));
        input.screen_rect = Some(all);
        // The picture with all letters starts small, and grows when it's needed.
        input.max_texture_side = Some(2048);
        self.context
            .data_mut(|data| data.insert_temp(Id::NULL, IsStill(self.is_still)));
        let mut orders = Vec::new();
        let context = self.context.clone();
        let output = context.run_ui(input, |ui| {
            let look = Look::of(ui);
            let (tabs, row) = all.split_top_bottom_at_y(TABS);
            ui.painter().rect_filled(tabs, 0, look.side);
            ui.painter().rect_filled(row, 0, look.page);
            self.show_tabs(ui, tabs, shown, &mut orders);
            self.show_row(ui, row, shown, &mut orders);
            let edge = Stroke::new(1.0, look.line);
            ui.painter().hline(all.x_range(), all.bottom() - 0.5, edge);
            self.show_line(ui, all, shown);
        });
        self.front = shown.front;
        self.width = width;
        (output, orders)
    }

    fn show_tabs(&mut self, ui: &mut Ui, all: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        let look = Look::of(ui);
        let bottom = all.bottom();
        let room = all.width() - 16.0 - BUTTON - 4.0;
        let count = shown.tabs.len().max(1) as f32;
        let width = (room / count).clamp(NARROWEST_TAB, WIDEST_TAB);
        // If not all of them fit, those around the one in front can be seen.
        let front = shown.tabs.iter().position(|tab| tab.number == shown.front);
        let front = front.unwrap_or(0) as f32;
        let hidden = (count * width - room).max(0.0);
        let left = ((front + 0.5) * width - room / 2.0).clamp(0.0, hidden);

        // Everything moves along at once with the edge of the window.
        if self.width != all.width() {
            self.places.clear();
            self.plate = None;
        }
        let is_first = self.places.is_empty();
        self.places
            .retain(|number, _| shown.tabs.iter().any(|tab| tab.number == *number));
        let rect = |place: Vec2| {
            Rect::from_min_max(pos2(place.x, 6.0), pos2(place.x + place.y.max(0.0), bottom))
        };
        let places: Vec<_> = (0_u16..)
            .zip(&shown.tabs)
            .map(|(place, tab)| {
                let to = vec2(8.0 - left + f32::from(place) * width, width);
                let from = if is_first { to } else { vec2(to.x, 0.0) };
                let glide = self.places.entry(tab.number);
                let now = glide.or_insert(Glide::resting(from)).follow(ui, to);
                if tab.number == shown.front {
                    let plate = self.plate.get_or_insert(Glide::resting(to));
                    let plate = rect(plate.follow(ui, to));
                    let painter = ui.painter_at(all.with_max_x(8.0 + room).with_min_x(8.0));
                    let round = CornerRadius {
                        nw: 9,
                        ne: 9,
                        ..Default::default()
                    };
                    painter.rect_filled(plate, round, look.page);
                }
                rect(now)
            })
            .collect();

        let mut inner = ui.new_child(UiBuilder::new().max_rect(all));
        inner.set_clip_rect(all.with_max_x(8.0 + room).with_min_x(8.0));
        for (tab, rect) in shown.tabs.iter().zip(places) {
            show_tab(&mut inner, rect, tab, tab.number == shown.front, orders);
        }
        let end = 8.0 + (count * width).min(room);
        let place = pos2(end + 4.0 + BUTTON / 2.0, all.center().y + 2.0);
        let plus = sign_button(ui, place, "New tab", true, |painter, center, ink| {
            look::icon(painter, Icon::Plus, center, 14.0, ink);
        });
        if plus.clicked() {
            orders.push(Order::NewTab);
        }
    }

    fn show_row(&mut self, ui: &mut Ui, all: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        let mut place = pos2(all.left() + 8.0 + BUTTON / 2.0, all.center().y);
        let has_page = shown.address.is_some();
        let buttons: [(_, _, _, Sign); 3] = [
            (
                "Back",
                shown.can_go_back,
                Order::Back,
                |painter, at, ink| {
                    look::icon(painter, Icon::Back, at, 16.0, ink);
                },
            ),
            ("Forward", shown.can_go_forward, Order::Forward, forward),
            ("Reload", has_page, Order::Reload, reload),
        ];
        for (name, is_enabled, order, sign) in buttons {
            if sign_button(ui, place, name, is_enabled, sign).clicked() {
                orders.push(order);
            }
            place.x += BUTTON + 2.0;
        }
        let left = place.x - BUTTON / 2.0 + 6.0;
        place.x = all.right() - 8.0 - BUTTON / 2.0;
        let vault = sign_button(ui, place, "Vault", shown.has_vault, |painter, at, ink| {
            look::icon(painter, Icon::Key, at, 16.0, ink);
        });
        if vault.clicked() {
            orders.push(Order::ShowVault);
        }
        let field = Rect::from_min_max(
            pos2(left, all.top() + 5.0),
            pos2((place.x - BUTTON / 2.0 - 6.0).max(left), all.bottom() - 6.0),
        );
        if self.typed.is_none() {
            self.show_address(ui, field, shown);
        }
        // Also right after the click, so that no letter goes to the page.
        if self.typed.is_some() {
            self.show_field(ui, field, orders);
        }
    }

    /// Shows whose page is in front. The site always fits, whatever else its owner puts around it.
    fn show_address(&mut self, ui: &mut Ui, rect: Rect, shown: &Shown) {
        let look = Look::of(ui);
        let address = shown.address.as_ref();
        let id = ui.make_persistent_id("address");
        let response = ui
            .interact(rect, id, Sense::focusable_noninteractive())
            .on_hover_cursor(egui::CursorIcon::Text);
        look::field_frame(ui, rect, false, false);
        // Not a click, because its end would take the selection from the field that comes here.
        let is_pressed = response.contains_pointer()
            && ui.input(|input| input.pointer.button_pressed(PointerButton::Primary));
        if is_pressed || response.gained_focus() {
            self.edit(address.map_or("", Url::as_str));
            return;
        }
        let mut inside = rect.shrink2(vec2(12.0, 0.0));
        let painter = ui.painter_at(inside);
        let Some(address) = address.map(Address::of) else {
            draw_hint(ui, &painter, inside);
            return;
        };
        let text = format!("{}{}{}", address.before, address.site, address.after);
        response.widget_info(|| {
            let warning = if address.is_secure {
                ""
            } else {
                ", not secure"
            };
            let name = format!("Address: {text}{warning}");
            WidgetInfo::labeled(Role::Button, true, name)
        });
        if !address.is_secure {
            let galley = painter.layout_no_wrap(
                "Not secure".into(),
                FontId::proportional(13.0),
                look.warning_text,
            );
            let size = galley.size() + vec2(14.0, 6.0);
            let left = rect.left_center() + vec2(6.0, -size.y / 2.0);
            let tile = Rect::from_min_size(left, size);
            ui.painter().rect_filled(tile, 5, look.warning_fill);
            ui.painter()
                .galley(tile.min + vec2(7.0, 3.0), galley, look.warning_text);
            inside.min.x = tile.right() + 8.0;
        }
        let lay_out = |text: String, color| painter.layout_no_wrap(text, FONT, color);
        let before = lay_out(address.before, look.muted);
        let site = lay_out(address.site, look.text);
        let after = lay_out(address.after, look.muted);
        // What is before the site is cut off at its start, and the site too if it's very long. A
        // mark shows that, because the rest can look like the name of another site.
        let end = inside.left() + before.size().x + site.size().x;
        let hidden = (end - inside.right()).max(0.0);
        let mut at = pos2(
            inside.left() - hidden,
            inside.center().y - site.size().y / 2.0,
        );
        if hidden > 0.0 {
            let mark = lay_out("…".into(), look.text);
            let left = pos2(inside.left(), at.y);
            inside.min.x += mark.size().x;
            painter.galley(left, mark, look.text);
        }
        let painter = ui.painter_at(inside);
        for part in [before, site, after] {
            let width = part.size().x;
            painter.galley(at, part, look.text);
            at.x += width;
        }
    }

    fn show_field(&mut self, ui: &mut Ui, rect: Rect, orders: &mut Vec<Order>) {
        let Some(typed) = &mut self.typed else { return };
        look::field_frame(ui, rect, true, false);
        let inside = rect.shrink2(vec2(12.0, 0.0));
        let mut inner = ui.new_child(UiBuilder::new().max_rect(inside));
        let height = ui.fonts_mut(|fonts| fonts.row_height(&FONT));
        let above = ((rect.height() - height) / 2.0).round() as i8;
        let edit = TextEdit::singleline(typed)
            .id(field())
            .font(FONT)
            .frame(Frame::new().inner_margin(Margin::symmetric(0, above)))
            .char_limit(LONGEST)
            .desired_width(inside.width());
        let output = edit.show(&mut inner);
        let response = output.response.response.accessible_name("Address");
        if typed.is_empty() {
            draw_hint(ui, &ui.painter_at(inside), inside);
        }
        if let Some(range) = output.cursor_range.filter(|_| response.has_focus()) {
            let at = output.galley.pos_from_cursor(range.primary).center();
            let at = output.galley_pos + (at - output.galley.rect.left_top());
            let painter = ui.painter_at(rect.shrink(2.0));
            look::caret(ui, &painter, rect.min, at, &mut self.caret);
        }
        let (is_entered, is_ended) = ui.input(|input| {
            let is_pressed = |wanted: Key| {
                let is_it = |event: &Event| matches!(event, Event::Key { key, pressed: true, .. } if *key == wanted);
                input.events.iter().any(is_it)
            };
            (is_pressed(Key::Enter), is_pressed(Key::Escape))
        });
        // An input method uses the Enter key too, and then the field keeps the keyboard.
        if response.lost_focus() && is_entered && !typed.trim().is_empty() {
            orders.push(Order::Open(std::mem::take(typed)));
        }
        if self.typed_in_click && ui.input(|input| input.pointer.any_click()) {
            self.typed_in_click = false;
            response.request_focus();
        }
        // Not `response.has_focus`, which is also over while the person is in another window.
        let has_focus = ui.memory(|memory| memory.has_focus(field()));
        if is_ended || !has_focus {
            self.typed = None;
            ui.request_repaint();
        }
    }

    /// The line at the bottom goes most of the way while a page loads, and the rest once it's there.
    fn show_line(&mut self, ui: &Ui, all: Rect, shown: &Shown) {
        let is_loading = (shown.tabs.iter()).any(|tab| tab.number == shown.front && tab.is_loading);
        let ink = f32::from(u8::from(is_loading));
        if self.front != shown.front {
            self.line = Tween::resting(if is_loading { 0.0 } else { 1.0 });
            self.line_ink = Tween::resting(ink);
        }
        let part = if is_loading {
            self.line.come_again();
            self.line.follow(ui, 0.8, 3.0)
        } else {
            self.line.follow(ui, 1.0, motion::CHANGE)
        };
        let seconds = if is_loading {
            motion::HOVER
        } else {
            2.0 * motion::CHANGE
        };
        let ink = self.line_ink.follow(ui, ink, seconds);
        if ink > 0.0 {
            let top = pos2(all.left(), all.bottom() - 2.0);
            let line = Rect::from_min_size(top, vec2(all.width() * part, 2.0));
            let color = Look::of(ui).accent.gamma_multiply(ink);
            // In a part of its own, so that nothing else has to be drawn again while it moves.
            ui.painter_at(all.with_min_y(top.y))
                .rect_filled(line, 0, color);
        }
    }
}

/// The text field with the address.
fn field() -> Id {
    Id::unique("typed address")
}

fn draw_hint(ui: &Ui, painter: &Painter, inside: Rect) {
    let text = "Search or type an address";
    let color = Look::of(ui).muted;
    painter.text(inside.left_center(), Align2::LEFT_CENTER, text, FONT, color);
}

fn show_tab(ui: &mut Ui, rect: Rect, tab: &Tab, is_front: bool, orders: &mut Vec<Order>) {
    let look = Look::of(ui);
    let id = Id::unique(("tab", tab.number));
    let response = ui.interact(rect, id, Sense::click());
    let is_hovered = response.contains_pointer();
    if !is_front {
        let hovered = f32::from(u8::from(is_hovered));
        let hovered = motion::follow(ui, id, hovered, motion::HOVER);
        let ground = look.quiet_hovered.gamma_multiply(hovered);
        let plate = rect.shrink2(vec2(2.0, 0.0)).with_max_y(rect.bottom() - 4.0);
        ui.painter().rect_filled(plate, 7, ground);
    }
    // The pin of a lock. It's lifted while the page is on its way, and falls in place after that.
    let up = f32::from(u8::from(tab.is_loading));
    let up = motion::follow(ui, id.with("pin"), up, motion::CHANGE);
    let middle = rect.center().y;
    let clip = rect.intersect(ui.clip_rect());
    let painter = ui.painter().with_clip_rect(clip);
    let ink = if is_front { look.accent } else { look.iron };
    look::pin(
        &painter,
        pos2(rect.left() + 15.0, middle + 1.0),
        0.55 * up,
        ink,
    );

    let has_cross = is_front || is_hovered || rect.width() > 110.0;
    let right = if has_cross { 30.0 } else { 8.0 };
    let text = Rect::from_min_max(
        pos2(rect.left() + 25.0, rect.top()),
        pos2(rect.right() - right, rect.bottom()),
    );
    let color = if is_front { look.text } else { look.muted };
    let name = look::readable(ui, &tab.name).into_owned();
    let galley = painter.layout_no_wrap(name, FontId::proportional(13.5), color);
    let is_cut = galley.size().x > text.width();
    let at = pos2(text.left(), middle - galley.size().y / 2.0);
    let painter = painter.with_clip_rect(text.intersect(clip));
    painter.galley(at, galley, color);
    if is_cut {
        let ground = if is_front { look.page } else { look.side };
        fade_out(&painter, text, ground);
    }

    look::focus_ring(ui, rect.shrink(4.0), &response, 6);
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, is_front, &tab.name));
    let is_pressed = response.is_pointer_button_down_on()
        && ui.input(|input| input.pointer.button_pressed(PointerButton::Primary));
    if (is_pressed || response.clicked()) && !is_front {
        orders.push(Order::ShowTab(tab.number));
    }
    let mut closes = response.middle_clicked();
    if has_cross && rect.width() > 40.0 {
        let place = pos2(rect.right() - 17.0, middle);
        let name = format!("Close tab: {}", tab.name);
        closes |=
            small_sign_button(ui, id.with("cross"), place, 20.0, &name, true, cross).clicked();
    }
    if closes {
        orders.push(Order::CloseTab(tab.number));
    }
}

/// The end of a text that is too long gets paler, instead of ending in the middle of a letter.
fn fade_out(painter: &Painter, text: Rect, ground: Color32) {
    let mut mesh = egui::Mesh::default();
    let left = text.right() - 18.0;
    for (x, color) in [(left, ground.gamma_multiply(0.0)), (text.right(), ground)] {
        mesh.colored_vertex(pos2(x, text.top()), color);
        mesh.colored_vertex(pos2(x, text.bottom()), color);
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 2, 3);
    painter.add(mesh);
}

/// Draws a small picture around a place.
type Sign = fn(&Painter, Pos2, Color32);

fn sign_button(ui: &Ui, center: Pos2, name: &str, is_enabled: bool, sign: Sign) -> Response {
    small_sign_button(ui, Id::unique(name), center, BUTTON, name, is_enabled, sign)
}

fn small_sign_button(
    ui: &Ui,
    id: Id,
    center: Pos2,
    size: f32,
    name: &str,
    is_enabled: bool,
    sign: Sign,
) -> Response {
    let look = Look::of(ui);
    let rect = Rect::from_center_size(center, Vec2::splat(size));
    let sense = if is_enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let response = ui.interact(rect, id, sense);
    let hovered = f32::from(u8::from(is_enabled && response.hovered()));
    let hovered = motion::follow(ui, id, hovered, motion::HOVER);
    let ground = look.quiet_hovered.gamma_multiply(hovered);
    ui.painter().rect_filled(rect, 7, ground);
    let ink = if is_enabled {
        look.muted.lerp_to_gamma(look.text, 0.45 + 0.55 * hovered)
    } else {
        look.iron.gamma_multiply(0.6)
    };
    sign(ui.painter(), center, ink);
    look::focus_ring(ui, rect.shrink(2.0), &response, 5);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, is_enabled, name));
    response
}

fn draw_lines(painter: &Painter, center: Pos2, ink: Color32, lines: &[&[(f32, f32)]]) {
    for points in lines {
        let points = points.iter().map(|(x, y)| center + vec2(*x, *y)).collect();
        painter.line(points, Stroke::new(1.5, ink));
    }
}

fn cross(painter: &Painter, center: Pos2, ink: Color32) {
    let lines: [&[_]; 2] = [&[(-3.5, -3.5), (3.5, 3.5)], &[(-3.5, 3.5), (3.5, -3.5)]];
    draw_lines(painter, center, ink, &lines);
}

/// [`Icon::Back`] the other way around.
fn forward(painter: &Painter, center: Pos2, ink: Color32) {
    draw_lines(
        painter,
        center,
        ink,
        &[&[(-2.4, -5.2), (2.8, 0.0), (-2.4, 5.2)]],
    );
}

/// Most of a circle, with a corner where it begins.
fn reload(painter: &Painter, center: Pos2, ink: Color32) {
    let round: Vec<_> = (0..=20_u8)
        .map(|step| {
            let angle = (20.0 + 15.5 * f32::from(step)).to_radians();
            (6.0 * angle.cos(), -6.0 * angle.sin())
        })
        .collect();
    let corner = [(5.8, -6.4), (5.8, -2.1), (1.5, -2.1)];
    draw_lines(painter, center, ink, &[&round, &corner]);
}
