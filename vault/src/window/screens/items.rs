//! The list of everything in the vault, and one login or passkey beside it.

use std::time::{Duration, Instant};

use egui::{Align, Event, Id, RichText, Sense, TextEdit, Ui, pos2, vec2};

use crate::crypto;
use crate::desk::{Command, Reply};
use crate::model::{About, Address, Algorithm, ItemId, Login, Matching, Summary};
use crate::secret::SecretString;
use crate::setup::LastCopy;
use crate::sites::Name;
use crate::window::app::{self, Desk, Effect, For, Next, Text};
use crate::window::date::date;
use crate::window::field::{self, SecretField, Typed};
use crate::window::look::{self, Icon, Kind, Look, Tone, button, first_stop};
use crate::window::motion;
use crate::window::question;
use crate::{Error, sites};

/// The secrets of a login stay here this long after the person has asked for one of them. The vault
/// asks who is there before it gives them out.
const KEEP_FOR: Duration = field::SHOW_FOR;
const LIST_WIDTH: f32 = 300.0;
const ROW: f32 = 54.0;
const ROW_GAP: f32 = 2.0;
/// How long a secret takes to appear, in seconds.
const APPEAR: f32 = 0.42;

const MATCHING: [(Matching, &str); 3] = [
    (Matching::WholeSite, "Whole website"),
    (Matching::ExactHost, "Only this address"),
    (Matching::Never, "Never here"),
];

#[derive(Default)]
pub struct Items {
    search: String,
    /// egui forgets this whenever a secret leaves the screen.
    scrolled: f32,
    /// The same for the page beside the list.
    page_scrolled: f32,
    chosen: Option<ItemId>,
    slide: Slide,
    detail: Detail,
    wish: Option<Wish>,
    /// Asks whether to delete the chosen one.
    deleting: Option<Deleting>,
    problem: Option<String>,
}

#[derive(Default)]
enum Detail {
    #[default]
    Summary,
    /// With everything that is secret in it, until it's time to forget it.
    Opened {
        login: Box<Login>,
        shown: Option<Secret>,
        /// When that appeared.
        since: Instant,
        until: Instant,
    },
    Edit(Box<Edit>),
}

/// The mark behind the chosen one goes from one place in the list to the next.
#[derive(Default)]
struct Slide {
    /// Which one it goes to, and its row.
    to: Option<(ItemId, usize)>,
    from: f32,
    /// When that one was chosen.
    start: Option<Instant>,
}

impl Slide {
    /// Where the mark is now, counted in rows.
    fn place(&mut self, ui: &Ui, now: Instant, id: ItemId, row: usize) -> f32 {
        let at = |slide: &Self, row: usize| {
            let part = motion::ease(motion::part(ui, now, slide.start, motion::CHANGE));
            slide.from + (row as f32 - slide.from) * part
        };
        if self.to.is_none_or(|(last, _)| last != id) {
            // The first mark is just there, but what was chosen still comes in.
            self.from = self.to.map_or(row as f32, |(_, last)| at(self, last));
            self.start = Some(now);
        }
        // The same one may have another row now, such as after a search.
        self.to = Some((id, row));
        at(self, row)
    }
}

/// One of the secrets of a login.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Secret {
    Password,
    Note,
    /// The place in the list of older ones.
    Previous(usize),
}

/// What the person wants to do with a login that the vault has to open first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wish {
    Show(Secret),
    Copy(Secret),
    /// The note and older passwords, or that there are none.
    Rest,
    Edit,
}

#[derive(Default)]
struct Deleting {
    also_from_backups: bool,
    /// What would go with it: see [`Reply::LastCopies`].
    last_copies: Vec<LastCopy>,
}

struct Edit {
    id: Option<ItemId>,
    /// What isn't changed here stays as it was.
    login: Login,
    before: Box<Login>,
    addresses: Vec<Address>,
    password: SecretField,
    /// Goes through egui's own field, because nobody can edit a long text without a cursor. That
    /// keeps copies until egui is thrown away, which happens when the person leaves this.
    note: Text,
    length: usize,
    with_symbols: bool,
    problem: Option<String>,
}

impl Edit {
    fn new(id: Option<ItemId>, login: Login) -> Self {
        let mut password = SecretField::password();
        password.set(login.password.reveal());
        let mut addresses = login.addresses.clone();
        if addresses.is_empty() {
            addresses.push(Address {
                url: String::new(),
                matching: Matching::default(),
            });
        }
        Self {
            id,
            addresses,
            password,
            note: Text::new(login.note.reveal().to_owned()),
            before: Box::new(login.clone()),
            login,
            length: 20,
            with_symbols: true,
            problem: None,
        }
    }

    /// The login with all changes, or why it can't be saved.
    fn finished(&self) -> Result<Login, String> {
        let mut login = self.login.clone();
        login.addresses = Vec::new();
        for address in &self.addresses {
            let text = address.url.trim();
            if text.is_empty() {
                continue;
            }
            let url = full_address(text).filter(|url| !sites::is_unreadable(url));
            let url = url.ok_or_else(|| {
                format!(
                    "“{}” isn't an address of a website.",
                    Name::new(text).text()
                )
            })?;
            login.addresses.push(Address {
                url,
                matching: address.matching,
            });
        }
        login.name = login.name.trim().to_owned();
        if login.name.is_empty() {
            let first = login.addresses.first();
            login.name = first
                .map(|address| sites::display_address(&address.url).text)
                .ok_or("Please give it a name or an address.")?;
        }
        // The session keeps the old one.
        login.password = self.password.secret();
        login.note = SecretString::from(self.note.as_str());
        Ok(login)
    }
}

const LOST_PASTE: &str = "What you pasted is missing. Please paste it again.";

/// People type `example.com`. An address that was saved before stays exactly as it was.
fn full_address(text: &str) -> Option<String> {
    let with_scheme = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let url = url::Url::parse(&with_scheme).ok()?;
    url.host_str().filter(|host| !host.is_empty())?;
    Some(with_scheme)
}

impl Items {
    pub fn is_editing(&self) -> bool {
        matches!(self.detail, Detail::Edit(_))
    }

    /// The login that is being edited, unless it's a new one.
    pub fn edited(&self) -> Option<ItemId> {
        match &self.detail {
            Detail::Edit(edit) => edit.id,
            _ => None,
        }
    }

    pub fn hide_at(&self) -> Option<Instant> {
        match self.detail {
            Detail::Opened { until, .. } => Some(until),
            _ => None,
        }
    }

    pub fn hide_if_due(&mut self, desk: &mut Desk) -> bool {
        let is_due = self.hide_at().is_some_and(|until| desk.now >= until);
        if is_due {
            self.hide(desk);
            // It may have taken several lines.
            desk.effects.push(Effect::Moved);
        }
        is_due
    }

    /// Forgets the secrets of the login that is open.
    pub fn hide(&mut self, desk: &mut Desk) {
        if matches!(self.detail, Detail::Opened { .. }) {
            self.detail = Detail::Summary;
            self.wish = None;
            desk.effects.push(Effect::Forget);
        }
    }

    /// Does what the person wanted with a login that arrived while the window was behind another one,
    /// such as the prompt of Windows Hello.
    pub fn go_on(&mut self, desk: &mut Desk) {
        if matches!(self.detail, Detail::Opened { .. })
            && let Some(wish) = self.wish.take()
        {
            self.fulfil(wish, desk);
        }
    }

    /// Another screen is shown now. True if there is something that would be lost.
    pub fn put_away(&mut self) -> bool {
        if let Detail::Edit(edit) = &mut self.detail {
            edit.password.hide();
        }
        self.is_editing()
    }

    /// The chosen one may have been deleted, or changed by a website.
    pub fn keep_in_view(&mut self, all: &[Summary], desk: &mut Desk) {
        let is_there = |id| all.iter().any(|summary| summary.id == id);
        if self.chosen.is_some_and(|id| !is_there(id)) && !self.is_editing() {
            self.chosen = None;
            self.hide(desk);
            self.detail = Detail::Summary;
        }
    }

    pub fn replied(&mut self, purpose: For, reply: Reply, desk: &mut Desk) {
        self.problem = None;
        match (purpose, reply) {
            (For::Showing(id), Reply::Login(login)) => {
                if self.chosen == Some(id) && !self.is_editing() {
                    self.detail = Detail::Opened {
                        login,
                        shown: None,
                        since: desk.now,
                        until: desk.now + KEEP_FOR,
                    };
                    if desk.is_in_front {
                        self.go_on(desk);
                    }
                }
            }
            (For::Saving, Reply::Done) => {
                desk.toast("Saved.");
                desk.effects.push(Effect::Guard);
                self.detail = Detail::Summary;
            }
            (For::Saving, reply) => {
                if let Detail::Edit(edit) = &mut self.detail {
                    edit.problem = Some(match reply {
                        Reply::Failed(Error::Locked) => {
                            "The vault has locked itself. Unlock it, and save again.".into()
                        }
                        reply => app::explain_reply(&reply)
                            .unwrap_or_else(|| "It isn't saved yet.".into()),
                    });
                }
            }
            (For::Deleting, Reply::Done) => {
                desk.toast("Deleted.");
                self.choose(None, desk);
            }
            (For::Deleting, Reply::LastCopies(lost)) if self.deleting.is_some() => {
                if let Some(deleting) = &mut self.deleting {
                    deleting.last_copies = lost;
                }
                desk.effects.push(Effect::Guard);
            }
            (_, reply) => {
                self.deleting = None;
                self.wish = None;
                self.problem = app::explain_reply(&reply);
                desk.effects.push(Effect::Guard);
            }
        }
    }

    fn choose(&mut self, id: Option<ItemId>, desk: &mut Desk) {
        self.hide(desk);
        self.chosen = id;
        self.page_scrolled = 0.0;
        self.detail = Detail::Summary;
        self.wish = None;
        self.deleting = None;
        self.problem = None;
    }

    /// Does it at once if the login is open, and otherwise once the vault has opened it.
    fn fulfil(&mut self, wish: Wish, desk: &mut Desk) {
        let Detail::Opened {
            login,
            shown,
            since,
            until,
        } = &mut self.detail
        else {
            if let Some(id) = self.chosen {
                self.wish = Some(wish);
                desk.start(Command::Show(id), For::Showing(id), "Opening the login…");
            }
            return;
        };
        *until = desk.now + KEEP_FOR;
        match wish {
            Wish::Show(secret) => {
                // Something else may have been on the screen until now, or this.
                if shown.is_some() {
                    desk.effects.push(Effect::Forget);
                }
                *shown = (*shown != Some(secret)).then_some(secret);
                *since = desk.now;
            }
            Wish::Copy(secret) => {
                if let Some(secret) = find(login, secret) {
                    desk.copy(secret.clone());
                }
            }
            Wish::Rest => {}
            Wish::Edit => {
                let login = std::mem::take(&mut **login);
                self.detail = Detail::Edit(Box::new(Edit::new(self.chosen, login)));
                desk.effects.push(Effect::Guard);
            }
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        typed: &mut Typed,
        desk: &mut Desk,
        all: &[Summary],
    ) -> Option<Next> {
        let look = Look::of(ui);
        let area = ui.max_rect();
        let (left, right) = area.split_left_right_at_x(area.left() + LIST_WIDTH);
        ui.painter().rect_filled(left, 0.0, look.side);
        (ui.painter()).vline(left.right(), area.y_range(), (1.0, look.line));
        let (list, below) = left.split_top_bottom_at_y(left.bottom() - 48.0);
        let list =
            egui::Rect::from_min_max(list.min + vec2(12.0, 14.0), list.max - vec2(12.0, 0.0));
        let builder = egui::UiBuilder::new().id_salt("list").max_rect(list);
        self.list(&mut ui.new_child(builder), desk, all);
        let next = below_list(ui, below, desk);
        // The one that was just chosen comes in beside the list.
        let part = motion::part(ui, desk.now, self.slide.start, motion::ENTER);
        let mut detail = motion::enter(ui, "detail", right, part);
        let width = 620.0;
        let chosen = all.iter().find(|summary| self.chosen == Some(summary.id));
        if self.is_editing() {
            look::page(&mut detail, "edit", width, |ui| self.edit(ui, typed, desk));
        } else if let Some(summary) = chosen {
            let mut scrolled = self.page_scrolled;
            look::page_at(&mut detail, "item", width, Some(&mut scrolled), |ui| {
                self.item(ui, desk, summary);
            });
            self.page_scrolled = scrolled;
        } else {
            nothing_chosen(&mut detail, all.is_empty());
        }
        next
    }

    fn list(&mut self, ui: &mut Ui, desk: &mut Desk, all: &[Summary]) {
        let look = Look::of(ui);
        let is_editing = self.is_editing();
        ui.horizontal(|ui| {
            ui.set_height(30.0);
            ui.add_space(4.0);
            look::lock_mark(ui, 20.0, 1.0);
            look::title(ui, "Your vault");
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(8.0);
                ui.add_enabled_ui(!is_editing, |ui| {
                    if look::icon_link(ui, Icon::Plus, "New login").clicked() {
                        self.choose(None, desk);
                        self.detail = Detail::Edit(Box::new(Edit::new(None, Login::default())));
                    }
                });
            });
        });
        ui.add_space(4.0);
        let edit = TextEdit::singleline(&mut self.search).hint_text("Search");
        let field = look::edit_field(ui, "Search", edit, 38);
        let at = field.rect.left_center() + vec2(20.0, 0.0);
        look::icon(ui.painter(), Icon::Search, at, 14.0, look.muted);
        ui.add_space(4.0);

        let wanted = self.search.trim().to_lowercase();
        let found: Vec<_> = (all.iter())
            .filter(|summary| fits(&summary.about, &wanted))
            .collect();
        if found.is_empty() {
            let text = if all.is_empty() {
                "Nothing here yet."
            } else {
                "Nothing fits your search."
            };
            ui.add_space(look::APART);
            look::quiet(ui, text);
            return;
        }
        let mut clicked = None;
        ui.spacing_mut().item_spacing.y = ROW_GAP;
        if self.chosen.is_none() {
            self.slide = Slide::default();
        }
        let row = found.iter().position(|it| self.chosen == Some(it.id));
        let mark = (self.chosen.zip(row)).map(|(id, row)| self.slide.place(ui, desk.now, id, row));
        let shown = egui::ScrollArea::vertical()
            .id_salt("all")
            .auto_shrink(false)
            .vertical_scroll_offset(self.scrolled)
            .show_rows(ui, ROW, found.len(), |ui, rows| {
                if let Some(mark) = mark {
                    let (first, step) = (rows.start as f32, ROW + ROW_GAP);
                    let at = ui.max_rect().min + vec2(0.0, (mark - first) * step);
                    let size = vec2(ui.available_width() - 6.0, ROW);
                    let rect = egui::Rect::from_min_size(at, size);
                    ui.painter().rect_filled(rect, 10.0, look.quiet_hovered);
                }
                for summary in found.get(rows).unwrap_or_default() {
                    if self.row(ui, summary).clicked() && !is_editing {
                        clicked = Some(summary.id);
                    }
                }
            });
        self.scrolled = shown.state.clamped_offset().y;
        if clicked.is_some() {
            self.choose(clicked, desk);
        }
    }

    fn row(&self, ui: &mut Ui, summary: &Summary) -> egui::Response {
        let look = Look::of(ui);
        let size = vec2(ui.available_width() - 6.0, ROW);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        // By its own id, so that the keyboard stays on it when the list changes.
        let id = Id::unique(("item", summary.id.0));
        let response = ui.interact(rect, id, Sense::click());
        let is_chosen = self.chosen == Some(summary.id);
        let hovered = f32::from(response.hovered() && !is_chosen);
        let hovered = motion::follow(ui, id, hovered, motion::HOVER);
        let ground = look.quiet_hovered.gamma_multiply(0.55 * hovered);
        ui.painter().rect_filled(rect, 10.0, ground);
        let (name, mut user, is_passkey) = titles(ui, &summary.about);
        if is_passkey {
            user = format!("Passkey for {user}");
        }
        let center = pos2(rect.left() + 27.0, rect.center().y);
        mark(ui, center, 34.0, &name, is_passkey);
        look::two_lines(ui, rect, 56.0, &name, &user);
        look::focus_ring(ui, rect.shrink(3.0), &response, 7);
        response.widget_info(|| {
            let label = format!("{name}, {user}");
            let role = egui::accesskit::Role::ListBoxOption;
            egui::WidgetInfo::selected(role, ui.is_enabled(), is_chosen, label)
        });
        response
    }

    fn item(&mut self, ui: &mut Ui, desk: &mut Desk, summary: &Summary) {
        let (name, user, is_passkey) = titles(ui, &summary.about);
        let (mut wants_edit, mut wants_delete) = (false, false);
        ui.horizontal_top(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(52.0, 52.0), Sense::hover());
            mark(ui, rect.center(), 52.0, &name, is_passkey);
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(Align::Min), |ui| {
                if self.deleting.is_none() {
                    let layout = egui::Layout::right_to_left(Align::Center);
                    ui.allocate_ui_with_layout(vec2(160.0, 52.0), layout, |ui| {
                        ui.spacing_mut().item_spacing.x = 18.0;
                        if !is_passkey {
                            wants_edit = button(ui, Kind::Quiet, "Edit").clicked();
                        }
                        wants_delete = look::link(ui, "Delete…").clicked();
                    });
                }
                ui.with_layout(egui::Layout::top_down(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    look::heading(ui, &name);
                    look::small(ui, &format!("Last changed on {}", date(summary.changed)));
                });
            });
        });
        ui.add_space(look::APART);
        look::problem_note(ui, self.problem.as_deref());
        if self.deleting.is_some() {
            self.confirm_delete(ui, desk, summary.id, &name, is_passkey);
            return;
        }
        match &summary.about {
            About::Passkey {
                rp_id,
                user_name,
                algorithm,
                ..
            } => passkey(ui, desk, rp_id, user_name, &user, *algorithm),
            About::Login {
                username,
                addresses,
                approved_sites,
                ..
            } => {
                let mut wish = None;
                if wants_edit {
                    wish = Some(Wish::Edit);
                }
                let opened = match &self.detail {
                    Detail::Opened {
                        login,
                        shown,
                        since,
                        until,
                    } => Some(Opened {
                        login,
                        shown: *shown,
                        since: *since,
                        until: *until,
                        now: desk.now,
                    }),
                    _ => None,
                };
                look::card(ui, |ui| {
                    with_copy(ui, desk, "User name", username, &user);
                    look::divide(ui);
                    secret(ui, "Password", Secret::Password, opened, &mut wish);
                    look::divide(ui);
                    used_on(ui, addresses, approved_sites);
                });
                rest(ui, opened, &mut wish);
                if let Some(wish) = wish {
                    self.fulfil(wish, desk);
                }
            }
        }
        if wants_delete {
            self.hide(desk);
            self.deleting = Some(Deleting::default());
            desk.effects.push(Effect::Guard);
        }
    }

    fn confirm_delete(
        &mut self,
        ui: &mut Ui,
        desk: &mut Desk,
        id: ItemId,
        name: &str,
        is_passkey: bool,
    ) {
        let Some(deleting) = &mut self.deleting else {
            return;
        };
        let mut is_over = false;
        look::card(ui, |ui| {
            look::title(ui, &format!("Delete “{name}”?"));
            ui.add_space(4.0);
            look::body(
                ui,
                if is_passkey {
                    "You won't be able to sign in with this passkey. Make sure that you have another \
                     way into this account first."
                } else {
                    "Its password will be gone. Make sure that you don't need it any more."
                },
            );
            ui.add_space(look::NEAR);
            let text = "Also remove it from all backups";
            look::checkbox(ui, &mut deleting.also_from_backups, text);
            look::small(
                ui,
                "Without this, older backups still have it, and you can get it back by restoring \
                 one.",
            );
            let loses_others = deleting.also_from_backups && !deleting.last_copies.is_empty();
            if loses_others {
                look::note_with(ui, Tone::Warning, |ui, color| {
                    let text = "Those backups are also the last ones with these. Afterwards nothing \
                                brings them back:";
                    look::colored(ui, color, text);
                    for lost in &deleting.last_copies {
                        let (name, user, _) = titles(ui, &lost.about);
                        let version = if lost.other_stays {
                            ": another version of it stays, but without everything from this one"
                        } else {
                            ""
                        };
                        look::colored(ui, color, &format!("•  {name}, {user}{version}"));
                    }
                });
            }
            look::buttons(ui, |ui| {
                let text = if loses_others {
                    "Delete anyway"
                } else {
                    "Delete"
                };
                if button(ui, Kind::Danger, text).clicked() {
                    let command = Command::Delete {
                        id,
                        also_from_backups: deleting.also_from_backups,
                        although_last_copies: loses_others,
                    };
                    desk.start(command, For::Deleting, "Deleting…");
                }
                is_over = first_stop(button(ui, Kind::Quiet, "Keep it")).clicked();
            });
        });
        if is_over {
            self.deleting = None;
            desk.effects.push(Effect::Guard);
        }
    }

    fn edit(&mut self, ui: &mut Ui, typed: &mut Typed, desk: &mut Desk) {
        let Detail::Edit(edit) = &mut self.detail else {
            return;
        };
        look::heading(
            ui,
            if edit.id.is_some() {
                "Edit login"
            } else {
                "New login"
            },
        );
        ui.add_space(look::NEAR);
        look::card(ui, |ui| {
            look::text_field(ui, "Name", &mut edit.login.name, "Such as My bank");
            ui.add_space(look::NEAR);
            look::text_field(ui, "User name", &mut edit.login.username, "");
            ui.add_space(look::NEAR);
            edit.password.show(ui, "Password", typed);
            generator(ui, edit);
        });
        ui.add_space(look::NEAR);
        look::card(ui, |ui| {
            look::title(ui, "Where to use it");
            ui.add_space(4.0);
            let mut removed = None;
            let count = edit.addresses.len();
            for (place, address) in edit.addresses.iter_mut().enumerate() {
                ui.push_id(place, |ui| {
                    let name = format!("Address {}", place + 1);
                    look::text_field(ui, &name, &mut address.url, "example.com");
                    ui.horizontal(|ui| {
                        look::choice(ui, &mut address.matching, &MATCHING);
                        if count > 1 && look::link(ui, "Remove").clicked() {
                            removed = Some(place);
                        }
                    });
                    ui.add_space(look::NEAR);
                });
            }
            if let Some(place) = removed {
                edit.addresses.remove(place);
            }
            if look::link(ui, "+ Add another address").clicked() {
                edit.addresses.push(Address {
                    url: String::new(),
                    matching: Matching::default(),
                });
            }
        });
        ui.add_space(look::NEAR);
        look::card(ui, |ui| {
            look::label(ui, "Note");
            let note = TextEdit::multiline(&mut *edit.note).desired_rows(3);
            if look::edit_field(ui, "Note", note, 14).changed() {
                look::lose_secrets(ui.ctx());
            }
            look::add_secrets(ui.ctx(), edit.note.chars().count());
        });
        if std::mem::take(&mut typed.has_lost_paste) {
            edit.problem = Some(LOST_PASTE.into());
            // The buttons are below this.
            desk.effects.push(Effect::Moved);
        } else if edit.problem.as_deref() == Some(LOST_PASTE) && is_pasting(ui) {
            edit.problem = None;
            desk.effects.push(Effect::Moved);
        }
        if let Some(problem) = &edit.problem {
            ui.add_space(look::NEAR);
            look::note(ui, Tone::Problem, problem);
        }
        let mut is_over = false;
        look::buttons(ui, |ui| {
            if button(ui, Kind::Main, "Save").clicked() {
                let finished = if desk.may_send(typed) {
                    edit.finished()
                } else {
                    Err(field::MISSING.into())
                };
                match finished {
                    Err(problem) => edit.problem = Some(problem),
                    Ok(login) => {
                        edit.problem = None;
                        let login = Box::new(login);
                        let (id, before) = (edit.id, edit.before.clone());
                        let command = Command::Save { id, before, login };
                        desk.start(command, For::Saving, "Saving…");
                    }
                }
            }
            is_over = button(ui, Kind::Quiet, "Cancel").clicked();
        });
        if is_over {
            desk.effects.push(Effect::Guard);
            self.detail = Detail::Summary;
        }
    }
}

fn is_pasting(ui: &Ui) -> bool {
    ui.input(|input| (input.events.iter()).any(|event| matches!(event, Event::Paste(_))))
}

/// What stays below the list when it scrolls.
fn below_list(ui: &mut Ui, area: egui::Rect, desk: &mut Desk) -> Option<Next> {
    let edge = (1.0, Look::of(ui).line);
    (ui.painter()).hline(area.x_range(), area.top(), edge);
    let builder = egui::UiBuilder::new()
        .id_salt("below")
        .max_rect(area.shrink2(vec2(20.0, 0.0)));
    let mut next = None;
    ui.scope_builder(builder, |ui| {
        ui.horizontal_centered(|ui| {
            if look::icon_link(ui, Icon::Nut, "Settings").clicked() {
                next = Some(Next::Settings);
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if look::icon_link(ui, Icon::Lock, "Lock").clicked() {
                    desk.start(Command::Lock, For::Locking, "Locking…");
                }
            });
        });
    });
    next
}

fn mark(ui: &Ui, center: egui::Pos2, size: f32, name: &str, is_passkey: bool) {
    if is_passkey {
        look::icon_mark(ui, center, size, Icon::Key);
    } else {
        look::letter_mark(ui, center, size, name);
    }
}

fn nothing_chosen(ui: &mut Ui, is_empty: bool) {
    let top = (ui.available_height() / 2.0 - 110.0).max(0.0);
    ui.vertical_centered(|ui| {
        ui.add_space(top);
        look::lock_mark(ui, 72.0, 1.0);
        ui.add_space(look::APART);
        let (title, text) = if is_empty {
            (
                "Your vault is empty",
                "Save a login on a website, make one here, or import them from another browser \
                 under Settings.",
            )
        } else {
            (
                "Your vault is open",
                "Choose a login or passkey on the left.",
            )
        };
        look::title(ui, title);
        ui.allocate_ui(vec2(ui.available_width().min(380.0), 0.0), |ui| {
            look::quiet(ui, text);
        });
    });
}

/// Name, user name, and whether it's a passkey. Cleaned, as websites and files choose these.
fn titles(ui: &Ui, about: &About) -> (String, String, bool) {
    let or = |name: &str, other: &str| match Name::new(name).text() {
        "" => other.to_owned(),
        text => text.to_owned(),
    };
    let (name, user, is_passkey) = match about {
        About::Login { name, username, .. } => (or(name, "(no name)"), username, false),
        About::Passkey {
            rp_id, user_name, ..
        } => {
            let site = question::address_text(ui, &site_of(rp_id));
            (site, user_name, true)
        }
    };
    (name, or(user, "(no user name)"), is_passkey)
}

/// The website of a passkey, or one that the person allowed.
fn site_of(host: &str) -> sites::Shown {
    sites::display_address(&format!("https://{host}"))
}

fn fits(about: &About, wanted: &str) -> bool {
    let has = |text: &str| text.to_lowercase().contains(wanted);
    match about {
        About::Login {
            name,
            username,
            addresses,
            ..
        } => has(name) || has(username) || addresses.iter().any(|address| has(&address.url)),
        About::Passkey {
            rp_id, user_name, ..
        } => has(rp_id) || has(user_name),
    }
}

fn passkey(
    ui: &mut Ui,
    desk: &mut Desk,
    site: &str,
    user_name: &str,
    shown: &str,
    algorithm: Algorithm,
) {
    look::card(ui, |ui| {
        let nothing = |_: &mut Ui| {};
        look::named(ui, "Website", nothing, |ui| {
            question::address(ui, &site_of(site), 15.0);
        });
        look::divide(ui);
        with_copy(ui, desk, "Account", user_name, shown);
        look::divide(ui);
        look::named(ui, "Protection", nothing, |ui| {
            let (tone, text, more) = if algorithm.is_quantum_safe() {
                (
                    Tone::Good,
                    "Quantum-safe",
                    "As far as anyone knows, even a future quantum computer can't break this \
                     passkey.",
                )
            } else {
                (
                    Tone::Warning,
                    "Not quantum-safe",
                    "The website only accepts older passkeys. They are safe today, but a future \
                     quantum computer may break them.",
                )
            };
            look::badge(ui, tone, text);
            look::small(ui, more);
        });
    });
}

fn find(login: &Login, secret: Secret) -> Option<&SecretString> {
    match secret {
        Secret::Password => Some(&login.password),
        Secret::Note => Some(&login.note),
        Secret::Previous(place) => login.previous.get(place).map(|it| &it.password),
    }
}

fn used_on(ui: &mut Ui, addresses: &[Address], approved_sites: &[String]) {
    let nothing = |_: &mut Ui| {};
    look::named(ui, "Used on", nothing, |ui| {
        if addresses.is_empty() {
            look::quiet(
                ui,
                "No website yet. Add an address, so that it can be filled in.",
            );
        }
        for address in addresses {
            let site = sites::display_address(&address.url);
            ui.horizontal_wrapped(|ui| {
                ui.label(question::address_text(ui, &site));
                let matching = MATCHING
                    .iter()
                    .find(|(value, _)| *value == address.matching);
                look::small(ui, matching.map_or("", |(_, text)| text));
            });
            question::warn(ui, &site);
        }
    });
    if !approved_sites.is_empty() {
        look::divide(ui);
        look::named(ui, "Also allowed on", nothing, |ui| {
            for site in approved_sites {
                question::address(ui, &site_of(site), 15.0);
            }
        });
    }
}

/// A login that is open, and which of its secrets is on the screen.
#[derive(Clone, Copy)]
struct Opened<'a> {
    login: &'a Login,
    shown: Option<Secret>,
    since: Instant,
    until: Instant,
    now: Instant,
}

/// The note and older passwords. Nobody knows whether there are any before the login is open.
fn rest(ui: &mut Ui, opened: Option<Opened<'_>>, wish: &mut Option<Wish>) {
    ui.add_space(look::NEAR);
    let Some(Opened { login, .. }) = opened else {
        if look::link(ui, "Show the note and older passwords").clicked() {
            *wish = Some(Wish::Rest);
        }
        return;
    };
    look::card(ui, |ui| {
        if login.note.reveal().is_empty() {
            look::quiet(ui, "There is no note.");
        } else {
            secret(ui, "Note", Secret::Note, opened, wish);
        }
        look::divide(ui);
        if login.previous.is_empty() {
            look::quiet(ui, "There are no older passwords.");
            return;
        }
        look::title(ui, "Older passwords");
        look::small(ui, "In case a website never took the new one.");
        for (place, previous) in login.previous.iter().enumerate() {
            look::divide(ui);
            let name = format!("Until {}", date(previous.replaced));
            secret(ui, &name, Secret::Previous(place), opened, wish);
        }
    });
}

/// A user name, in the form that can be shown and the real one to copy.
fn with_copy(ui: &mut Ui, desk: &mut Desk, name: &str, user_name: &str, shown: &str) {
    let copy = |ui: &mut Ui| {
        if !user_name.is_empty()
            && (look::link(ui, "Copy").accessible_name("Copy the user name")).clicked()
        {
            desk.copy(user_name.into());
        }
    };
    look::named(ui, name, copy, |ui| look::plain(ui, shown));
}

fn secret(
    ui: &mut Ui,
    name: &str,
    which: Secret,
    opened: Option<Opened<'_>>,
    wish: &mut Option<Wish>,
) {
    let shown = opened.filter(|it| it.shown == Some(which));
    let actions = |ui: &mut Ui| {
        let copy = look::link(ui, "Copy").accessible_name(format!("Copy: {name}"));
        if copy.clicked() {
            *wish = Some(Wish::Copy(which));
        }
        let text = if shown.is_some() { "Hide" } else { "Show" };
        let toggle = look::link(ui, text).accessible_name(format!("{text}: {name}"));
        if toggle.clicked() {
            *wish = Some(Wish::Show(which));
        }
    };
    look::named(ui, name, actions, |ui| {
        let text = shown.and_then(|it| find(it.login, which));
        let part = shown.map_or(1.0, |it| motion::part(ui, it.now, Some(it.since), APPEAR));
        let has_lines = which == Secret::Note;
        look::secret_text(ui, name, text.map(SecretString::reveal), has_lines, part);
        if let Some(it) = shown {
            let left = it.until.saturating_duration_since(it.now);
            look::time_left(ui, left.as_secs_f32() / KEEP_FOR.as_secs_f32());
        }
    });
}

fn generator(ui: &mut Ui, edit: &mut Edit) {
    ui.horizontal(|ui| {
        if look::link(ui, "Make a random one").clicked() {
            let password = random_password(edit.length, edit.with_symbols);
            edit.password.set(password.reveal());
        }
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            look::checkbox(ui, &mut edit.with_symbols, "Symbols");
            if look::link(ui, "+").accessible_name("Longer").clicked() {
                edit.length = (edit.length + 1).min(64);
            }
            ui.label(RichText::new(format!("{} characters", edit.length)).size(14.0));
            if look::link(ui, "–").accessible_name("Shorter").clicked() {
                edit.length = (edit.length - 1).max(12);
            }
        });
    });
}

/// Every character is as likely as every other one. Those that look like others are left out.
fn random_password(length: usize, with_symbols: bool) -> SecretString {
    const LETTERS: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    const ALL: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789!#$%&*+-=?@_";
    let from = if with_symbols { ALL } else { LETTERS };
    let has = |password: &str, kind: fn(char) -> bool| password.contains(kind);
    loop {
        let mut password = Text::new(String::with_capacity(length));
        while password.len() < length {
            // Bytes above the last multiple would make the first characters more likely.
            let byte = usize::from(crypto::random_array::<1>()[0]);
            if byte < 256 / from.len() * from.len() {
                password.push(char::from(from[byte % from.len()]));
            }
        }
        // Many websites want one of each kind.
        if has(&password, |letter| letter.is_ascii_lowercase())
            && has(&password, |letter| letter.is_ascii_uppercase())
            && has(&password, |letter| letter.is_ascii_digit())
            && (!with_symbols || has(&password, |letter| letter.is_ascii_punctuation()))
        {
            return SecretString::from(password.as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_passwords_have_what_websites_want() {
        for (length, with_symbols) in [(12, true), (20, true), (64, false)] {
            for _ in 0..50 {
                let password = random_password(length, with_symbols);
                let password = password.reveal();
                assert_eq!(password.len(), length);
                assert!(!password.contains(['l', 'I', 'O', '0', '1']));
                let symbols = password.contains(|letter: char| letter.is_ascii_punctuation());
                assert_eq!(symbols, with_symbols);
            }
        }
    }

    #[test]
    fn saves_only_real_addresses() {
        let edit = |url: &str| {
            let mut edit = Edit::new(None, Login::default());
            edit.addresses[0].url = url.into();
            edit.password.set("one");
            edit.finished()
        };
        let login = edit(" example.com/login ").unwrap();
        assert_eq!(login.addresses[0].url, "https://example.com/login");
        assert_eq!(login.name, "example.com");
        assert_eq!(
            edit("http://a.test").unwrap().addresses[0].url,
            "http://a.test"
        );
        // The vault doesn't read those with a user name, so it would never offer the login there.
        for bad in ["not an address", "me@example.com", "exam\tple.com"] {
            assert!(edit(bad).is_err(), "{bad:?}");
        }
        // Nothing at all to find it by.
        assert!(edit("").is_err());
    }
}
