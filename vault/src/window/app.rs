//! What the main window shows and does, without knowing about the system's windows. It sends
//! commands to the session and never waits for the replies.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use egui::Ui;
use zeroize::Zeroizing;

use super::field::Typed;
use super::folders::Folders;
use super::look::{self, Icon, Kind, Look, Tone, button};
use super::motion;
use super::screens::change::Change;
use super::screens::export::{Export, MoveOut};
use super::screens::import::{Import, MoveIn};
use super::screens::items::Items;
use super::screens::restore::Restore;
use super::screens::settings;
use super::screens::setup::Setup;
use super::{Send, clipboard, date, folders};
use crate::backup::Backup;
use crate::desk::{Command, Overview, Reply};
use crate::model::ItemId;
use crate::recovery::RecoveryCode;
use crate::secret::SecretString;
use crate::setup::Notices;
use crate::sites::Name;
use crate::{Error, Result};

/// Short commands are done before anybody notices, and then nothing flickers.
const SHOW_WORK_AFTER: Duration = Duration::from_millis(250);
/// How often to look for a reply, at first and later.
const QUICK: Duration = Duration::from_millis(15);
const SLOW: Duration = Duration::from_millis(80);
const QUICK_FOR: Duration = Duration::from_secs(1);
/// Nobody tells the window what the browser has changed, so this is how long it can take until the
/// window shows that.
const LOOK_AGAIN: Duration = Duration::from_secs(5);
const TOAST_FOR: Duration = Duration::from_secs(4);
/// How long it takes in seconds until the vault has opened or closed on the screen. Shorter than the
/// time that nothing can be pressed.
const OPENING: f32 = 0.49;
const CLOSING: f32 = 0.4;
/// The lock on the screen that unlocks the vault.
const LOCK: f32 = 44.0;

pub enum Screen {
    /// Until the session has said what there is.
    Starting,
    Setup(Box<Setup>),
    Locked,
    Items(Box<Items>),
    Settings,
    Import(Box<Import>),
    Export(Box<Export>),
    MoveOut(Box<MoveOut>),
    MoveIn(Box<MoveIn>),
    Change(Box<Change>),
    Restore(Box<Restore>),
}

/// What the parts around this one have to do.
pub enum Effect {
    Copy(SecretString),
    /// Something secret has left the screen, so everything that egui knows has to go.
    Forget,
    /// There may be another button now where the last one was. A double click or a held key mustn't
    /// reach it, so everything waits until it could be read. Also does the same as `Forget`.
    Guard,
    /// Waits too, but nothing secret has left the screen. The page stays where it was scrolled to.
    Wait,
    /// Something is somewhere else now, so clicks wait. The person can go on typing.
    Moved,
    /// Find out whether Windows Hello could be set up.
    LookForMethod,
    /// Let Windows Hello make a key for the vault.
    SetUpMethod,
}

/// What a command was sent for.
pub enum For {
    Unlocking,
    Locking,
    Creating,
    Showing(ItemId),
    Saving,
    Deleting,
    Reading(PathBuf),
    Storing,
    MovingIn,
    DeletingFile,
    Exporting,
    MovingOut,
    Changing,
    Restoring,
    Confirming,
    Repairing,
}

impl For {
    /// For when the screen that wanted it is gone.
    fn what_failed(&self) -> &'static str {
        match self {
            Self::Unlocking => "Your vault couldn't be unlocked.",
            Self::Locking => "Your vault couldn't be locked.",
            Self::Creating => "Your vault couldn't be made.",
            Self::Showing(_) => "The login couldn't be opened.",
            Self::Saving => {
                "The login that you were editing isn't saved yet. It's still in the vault's window."
            }
            Self::Deleting => "What you wanted to delete is still there.",
            Self::Reading(_) => "The file couldn't be read.",
            Self::Storing | Self::MovingIn => "The import didn't work.",
            Self::DeletingFile => "The file with your passwords is still there.",
            Self::Exporting | Self::MovingOut => "The file couldn't be written.",
            Self::Changing => "Your master password is still the old one.",
            Self::Restoring => "The backup couldn't be restored.",
            Self::Confirming => "The older vaults and backups are still there.",
            Self::Repairing => "That didn't work.",
        }
    }
}

struct Running {
    reply: Receiver<Reply>,
    since: Instant,
    purpose: For,
    /// What to show meanwhile.
    text: &'static str,
    is_shown: bool,
}

/// What every screen can use.
pub struct Desk {
    send: Send,
    running: Option<Running>,
    pub folders: Folders,
    pub effects: Vec<Effect>,
    pub now: Instant,
    /// Whether the person can see the window and works with it.
    pub is_in_front: bool,
    /// Windows Hello works on this computer, but the vault doesn't use it yet.
    pub can_set_up: bool,
    /// A login that was being edited waits for the person to unlock this vault.
    has_draft: bool,
    toast: Option<Toast>,
    /// How the screen came here, and when.
    arrival: Option<(Arrival, Instant)>,
    /// Where the lock is on its screen.
    lock_at: egui::Pos2,
}

struct Toast {
    text: String,
    since: Instant,
    /// Something was done, and not refused.
    is_good: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arrival {
    Opening,
    Closing,
    Other,
}

impl Desk {
    /// Sends a command, unless another one isn't finished yet.
    pub fn start(&mut self, command: Command, purpose: For, text: &'static str) {
        if self.running.is_none() {
            // The person has typed the master password for these, whose length nobody has to see any
            // more. They take a while in any case, so nothing flickers.
            let is_shown = matches!(purpose, For::Creating | For::Changing | For::Restoring);
            self.effects.extend(is_shown.then_some(Effect::Forget));
            self.running = Some(Running {
                reply: (self.send)(command),
                since: self.now,
                purpose,
                text,
                is_shown,
            });
        }
    }

    /// Whether what the person typed can be saved or sent. If not, a second click has to wait until
    /// they had time to read why.
    pub fn may_send(&mut self, typed: &Typed) -> bool {
        self.effects.extend(typed.is_cut.then_some(Effect::Moved));
        !typed.is_cut
    }

    pub fn copy(&mut self, text: SecretString) {
        self.effects.push(Effect::Copy(text));
        let seconds = clipboard::KEEP_FOR.as_secs();
        self.toast(format!(
            "Copied. The clipboard is cleared in {seconds} seconds."
        ));
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            since: self.now,
            is_good: true,
        });
    }

    /// Another page of the same screen comes in.
    pub fn arrive(&mut self) {
        self.arrival = Some((Arrival::Other, self.now));
        self.effects.push(Effect::Guard);
    }

    pub fn refuse(&mut self, text: &'static str) {
        if self.toast.as_ref().is_some_and(|toast| toast.text == text) {
            // Or it would come in again with each letter, and never be there.
            return;
        }
        self.toast(text);
        if let Some(toast) = &mut self.toast {
            toast.is_good = false;
        }
    }

    /// How far the screen has come, if it came this way.
    fn arrived(&self, ui: &Ui, way: Arrival, seconds: f32) -> f32 {
        let start = self.arrival.filter(|(it, _)| *it == way);
        motion::part(ui, self.now, start.map(|(_, start)| start), seconds)
    }
}

pub struct App {
    pub desk: Desk,
    pub overview: Option<Overview>,
    pub screen: Screen,
    /// A login that was being edited when its screen went away. It waits here, because nothing is
    /// worse than losing a new password that a website has already.
    draft: Option<Box<Items>>,
    /// The answer to the look of now and then.
    look: Option<Receiver<Reply>>,
    look_at: Instant,
    pub news: News,
    /// Whether the person opened the window, and not only a question.
    pub is_open: bool,
}

impl App {
    pub fn new(send: Send, folders: Folders, now: Instant) -> Self {
        Self {
            desk: Desk {
                send,
                running: None,
                folders,
                effects: Vec::new(),
                now,
                is_in_front: false,
                can_set_up: false,
                has_draft: false,
                toast: None,
                arrival: None,
                lock_at: egui::Pos2::ZERO,
            },
            overview: None,
            screen: Screen::Starting,
            draft: None,
            look: None,
            look_at: now,
            news: News::default(),
            is_open: false,
        }
    }

    pub fn open(&mut self) {
        if !self.is_open {
            self.is_open = true;
            self.screen = Screen::Starting;
            self.look_at = self.desk.now;
        }
    }

    /// Forgets everything except a draft, as nobody sees it any more. A command that is running goes
    /// on.
    pub fn close(&mut self) {
        self.is_open = false;
        self.overview = None;
        self.look = None;
        self.go_to(Screen::Starting);
        self.desk.toast = None;
        // The reply would have passwords in it, and nobody wants to know if it didn't work.
        (self.desk.running).take_if(|it| matches!(it.purpose, For::Showing(_) | For::Reading(_)));
    }

    /// Whether something that is being edited waits for the person to come back.
    pub fn has_draft(&self) -> bool {
        self.draft.is_some()
    }

    /// Whether a login that is being edited is on the screen.
    pub fn is_editing(&self) -> bool {
        matches!(&self.screen, Screen::Items(items) if items.is_editing())
    }

    fn go_to(&mut self, screen: Screen) {
        if matches!(screen, Screen::Settings) {
            self.desk.effects.push(Effect::LookForMethod);
        }
        let way = match (&self.screen, &screen) {
            (_, Screen::Starting) => None,
            (Screen::Locked, Screen::Items(_)) => Some(Arrival::Opening),
            (Screen::Starting, Screen::Locked) => Some(Arrival::Other),
            (_, Screen::Locked) => Some(Arrival::Closing),
            _ => Some(Arrival::Other),
        };
        self.desk.arrival = way.map(|way| (way, self.desk.now));
        if let Screen::Items(mut items) = std::mem::replace(&mut self.screen, screen)
            && items.put_away()
        {
            self.draft = Some(items);
        }
        self.desk.effects.push(Effect::Guard);
    }

    /// Takes replies and looks at the clock. True if something has changed.
    pub fn wake(&mut self, now: Instant) -> bool {
        self.desk.now = now;
        let mut changed = false;
        if let Some(mut running) = self.desk.running.take() {
            match running.reply.try_recv() {
                Err(TryRecvError::Empty) => {
                    let is_late = now >= running.since + SHOW_WORK_AFTER;
                    changed = is_late && !std::mem::replace(&mut running.is_shown, is_late);
                    self.desk.running = Some(running);
                }
                Ok(reply) => {
                    self.replied(running.purpose, reply);
                    changed = true;
                }
                // The session has ended.
                Err(TryRecvError::Disconnected) => {
                    self.replied(running.purpose, Reply::Declined);
                    changed = true;
                }
            }
        }
        if let Some(look) = &self.look {
            match look.try_recv() {
                Err(TryRecvError::Empty) => {}
                reply => {
                    self.look = None;
                    if let Ok(Reply::Overview(overview)) = reply {
                        changed |= self.looked(*overview);
                    }
                }
            }
        } else if self.is_open && self.desk.running.is_none() && now >= self.look_at {
            self.look = Some((self.desk.send)(Command::Look));
            self.look_at = now + LOOK_AGAIN;
        }
        if (self.desk.toast.as_ref()).is_some_and(|toast| now >= toast.since + TOAST_FOR) {
            self.desk.toast = None;
            changed = true;
        }
        if let Screen::Items(items) = &mut self.screen {
            changed |= items.hide_if_due(&mut self.desk);
        }
        changed
    }

    /// When [`App::wake`] has something to do next.
    pub fn wake_at(&self) -> Option<Instant> {
        let now = self.desk.now;
        let waits = self.desk.running.is_some() || self.look.is_some();
        // The session may be busy for minutes, with a question to the person.
        let is_new = (self.desk.running.as_ref()).is_some_and(|it| now < it.since + QUICK_FOR);
        let look_for_reply = if is_new { QUICK } else { SLOW };
        let hide_at = match &self.screen {
            Screen::Items(items) => items.hide_at(),
            _ => None,
        };
        [
            waits.then(|| now + look_for_reply),
            (self.is_open && !waits).then_some(self.look_at),
            self.desk
                .toast
                .as_ref()
                .map(|toast| toast.since + TOAST_FOR),
            hide_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The window came to the front or went behind another one, where nobody is reading a password
    /// that is shown.
    pub fn set_in_front(&mut self, is_in_front: bool) {
        self.desk.is_in_front = is_in_front;
        if let Screen::Items(items) = &mut self.screen {
            if is_in_front {
                items.go_on(&mut self.desk);
            } else {
                items.hide(&mut self.desk);
            }
        }
    }

    pub fn drop_file(&mut self, path: PathBuf) {
        if folders::is_elsewhere(&path) {
            return self.desk.refuse(folders::ELSEWHERE);
        }
        match &mut self.screen {
            Screen::Import(import) => import.read(path, &mut self.desk),
            Screen::MoveIn(moving) => moving.choose(path, &mut self.desk),
            Screen::Restore(restore) => restore.choose(path, &mut self.desk),
            Screen::Items(items) if !items.is_editing() => {
                let mut import = Box::new(Import::new(&self.desk));
                import.read(path, &mut self.desk);
                self.go_to(Screen::Import(import));
            }
            _ => {}
        }
    }

    /// Takes the newest state of the vault. True if the person can see a difference.
    fn looked(&mut self, overview: Overview) -> bool {
        let before = self.overview.replace(overview);
        let Some(overview) = &self.overview else {
            return false;
        };
        let is_locked = overview.items.is_none();
        match &mut self.screen {
            Screen::Starting => {}
            Screen::Locked if is_locked => return false,
            Screen::Locked => {}
            Screen::Items(_) if is_locked => {
                self.go_to(Screen::Locked);
                return true;
            }
            Screen::Items(items) => {
                let all = overview.items.as_deref().unwrap_or_default();
                items.keep_in_view(all, &mut self.desk);
                return before.is_none_or(|before| before.items != overview.items);
            }
            _ => return true,
        }
        self.go_home();
        true
    }

    /// The first screen for what there is.
    pub fn go_home(&mut self) {
        let screen = match &self.overview {
            None => Screen::Starting,
            Some(overview) if !overview.exists => {
                Screen::Setup(Box::new(Setup::new(!overview.backups.is_empty())))
            }
            Some(overview) if overview.items.is_none() => Screen::Locked,
            Some(_) => {
                let items = self.draft.take().unwrap_or_default();
                if let Some(id) = items.edited() {
                    // Nothing depends on the reply.
                    (self.desk.send)(Command::Shown(id));
                }
                Screen::Items(items)
            }
        };
        self.go_to(screen);
    }

    /// Starts from the beginning, with a new look at the vault.
    fn start_again(&mut self) {
        self.go_to(Screen::Starting);
        self.look_now();
    }

    /// The next [`App::wake`] asks the session what there is.
    pub fn look_now(&mut self) {
        // An answer that is on its way may be from before the change.
        self.look = None;
        self.look_at = self.desk.now;
    }

    /// The person may have closed the window in the meantime, or be on another screen.
    fn replied(&mut self, purpose: For, reply: Reply) {
        let desk = &mut self.desk;
        // It worked, but not completely.
        let reply = match reply {
            Reply::Unfinished(error) => {
                self.news.unfinished(&error);
                Reply::Done
            }
            reply => reply,
        };
        if matches!(
            (&purpose, &reply),
            (For::Creating, Reply::Done) | (For::Restoring, Reply::Restored { .. })
        ) {
            // It was of another vault, whose owner may be somebody else.
            self.draft = None;
        }
        match (&mut self.screen, purpose, reply) {
            (_, For::Locking, Reply::Done) => self.go_to(Screen::Locked),
            (_, For::Creating, Reply::Done) => {
                self.desk.toast("Your vault is ready.");
                self.start_again();
            }
            (Screen::Setup(setup), For::Creating, reply) => setup.failed(&reply),
            // This screen says by itself when its buttons change their places.
            (
                Screen::Items(items),
                purpose @ (For::Showing(_) | For::Saving | For::Deleting),
                reply,
            ) => {
                items.replied(purpose, reply, desk);
                return self.look_now();
            }
            (Screen::Import(import), purpose, reply) => import.replied(purpose, reply),
            (Screen::MoveIn(moving), purpose, reply) => moving.replied(purpose, reply),
            (Screen::Export(export), _, reply) => export.replied(reply),
            (Screen::MoveOut(moving), _, reply) => moving.replied(reply),
            (Screen::Change(_), For::Changing, Reply::Done) => {
                self.desk.toast("Your master password is changed.");
                self.go_to(Screen::Settings);
            }
            (Screen::Change(change), _, reply) => change.failed(&reply),
            (Screen::Restore(restore), For::Restoring, reply) => restore.replied(reply),
            (_, For::Confirming, Reply::Done) => {
                self.desk
                    .toast("Done. Older vaults and backups are cleaned up from now on.");
                self.start_again();
            }
            // It stays, because a new one about the same may have just come.
            (_, For::Repairing, Reply::Done) => {
                desk.toast("Done. If there is a message about it, you can close it.");
            }
            (_, For::Saving, Reply::Done) => {
                self.draft = None;
                desk.toast("Saved.");
            }
            (_, purpose, reply) => {
                if let Some(why) = explain_reply(&reply) {
                    self.news.failed(purpose.what_failed(), &why);
                }
            }
        }
        self.desk.effects.push(Effect::Guard);
        self.look_now();
    }

    pub fn show(&mut self, ui: &mut Ui, typed: &mut Typed) {
        let look = Look::of(ui);
        let all = ui.max_rect();
        ui.painter().rect_filled(all, 0.0, look.page);
        let mut rest = all;
        rest.max.y = footer(ui, rest);
        let had_news = !self.news.is_empty();
        rest.min.y = self.news.show(ui, rest);
        if had_news && self.news.is_empty() {
            // Everything below it moves up.
            self.desk.effects.push(Effect::Wait);
        }
        let mut ui = ui.new_child(egui::UiBuilder::new().id_salt("screen").max_rect(rest));
        let ui = &mut ui;
        let running = self.desk.running.as_ref();
        if let Some(running) = running.filter(|running| running.is_shown) {
            working(ui, running.text);
        } else {
            let part = self.desk.arrived(ui, Arrival::Other, motion::ENTER);
            let mut ui = motion::enter(ui, "arriving", rest, part);
            let is_items = matches!(self.screen, Screen::Items(_));
            self.show_screen(&mut ui, typed);
            if is_items {
                self.show_opening(&ui, rest);
            }
        }
        self.show_toast(ui, all);
    }

    fn show_screen(&mut self, ui: &mut Ui, typed: &mut Typed) {
        let desk = &mut self.desk;
        desk.has_draft = self.draft.is_some();
        let overview = self.overview.as_ref();
        let next = match &mut self.screen {
            Screen::Starting => None,
            Screen::Setup(setup) => setup.show(ui, typed, desk),
            Screen::Locked => locked(ui, desk),
            Screen::Items(items) => {
                let all = overview.and_then(|overview| overview.items.as_deref());
                items.show(ui, typed, desk, all.unwrap_or_default())
            }
            Screen::Settings => overview.and_then(|overview| settings::show(ui, desk, overview)),
            Screen::Import(import) => import.show(ui, desk),
            Screen::Export(export) => export.show(ui, desk),
            Screen::MoveOut(moving) => moving.show(ui, desk),
            Screen::MoveIn(moving) => moving.show(ui, typed, desk),
            Screen::Change(change) => change.show(ui, typed, desk),
            Screen::Restore(restore) => restore.show(
                ui,
                typed,
                desk,
                overview
                    .map(|overview| overview.backups.as_slice())
                    .unwrap_or_default(),
            ),
        };
        let screen = match next {
            None => return,
            Some(Next::Home) => return self.start_again(),
            Some(Next::Settings) => Screen::Settings,
            Some(Next::Import) => Screen::Import(Box::new(Import::new(&self.desk))),
            Some(Next::Export) => Screen::Export(Box::new(Export::new(&self.desk))),
            Some(Next::MoveOut) => Screen::MoveOut(Box::new(MoveOut::new(&self.desk))),
            Some(Next::MoveIn) => Screen::MoveIn(Box::new(MoveIn::new(&self.desk))),
            Some(Next::Change) => Screen::Change(Box::default()),
            Some(Next::Restore) => Screen::Restore(Box::default()),
        };
        self.go_to(screen);
    }

    /// The lock turns, and then its edge opens to what is behind it.
    fn show_opening(&self, ui: &Ui, all: egui::Rect) {
        let part = self.desk.arrived(ui, Arrival::Opening, OPENING);
        if part >= 1.0 {
            return;
        }
        let look = Look::of(ui);
        let center = self.desk.lock_at;
        let painter = ui.painter().with_clip_rect(all);
        let turned = motion::heavy(motion::step(part, 0.0, 0.34));
        let opened = motion::ease(motion::step(part, 0.34, 1.0));
        let farthest = [
            all.left_top(),
            all.right_top(),
            all.left_bottom(),
            all.right_bottom(),
        ]
        .map(|corner| corner.distance(center))
        .into_iter()
        .fold(0.0, f32::max);
        let inside = LOCK - look::RIM;
        if opened == 0.0 {
            painter.rect_filled(all, 0.0, look.page);
            look::lock(&painter, center, LOCK, turned, look);
        } else {
            let radius = inside + (farthest + look::RIM - inside) * opened;
            look::iris(&painter, all, center, radius, look);
        }
    }

    fn show_toast(&self, ui: &Ui, all: egui::Rect) {
        let Some(Toast {
            text,
            since,
            is_good,
        }) = &self.desk.toast
        else {
            return;
        };
        let look = Look::of(ui);
        let part = motion::part(ui, self.desk.now, Some(*since), 0.6);
        // It leaves as it came.
        let leaves_at = *since + TOAST_FOR - Duration::from_secs_f32(motion::ENTER);
        let wait = leaves_at.saturating_duration_since(self.desk.now);
        let gone = if motion::is_still(ui) {
            0.0
        } else if wait.is_zero() {
            motion::part(ui, self.desk.now, Some(leaves_at), motion::ENTER)
        } else {
            ui.request_repaint_after(wait);
            0.0
        };
        let up = motion::ease(motion::step(part, 0.0, 0.5)) * (1.0 - motion::ease(gone));
        let left = if *is_good { 26.0 } else { 0.0 };
        let room = all.width() - 2.0 * look::FAR - 36.0 - left;
        let galley = (ui.painter()).layout(text.clone(), look::strong(14.0), look.page, room);
        let size = galley.size() + egui::vec2(36.0 + left, 22.0);
        let below = egui::vec2(0.0, 48.0 + size.y / 2.0 - 16.0 * (1.0 - up));
        let rect = egui::Rect::from_center_size(all.center_bottom() - below, size);
        let response = ui.interact(rect, ui.scope_id().with("toast"), egui::Sense::hover());
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Label, true, text));
        // Screen readers say it at once.
        ui.accesskit_node_builder(response.id, |node| {
            node.set_live(egui::accesskit::Live::Polite);
        });
        let mut painter = ui.painter().clone();
        painter.multiply_opacity(up);
        // Over everything else, in the opposite colors.
        painter.rect_filled(rect, 10.0, look.text);
        let at = rect.left_center() + egui::vec2(18.0 + left, -galley.size().y / 2.0);
        painter.galley(at, galley, look.page);
        if *is_good {
            let drawn = motion::step(part, 0.45, 1.0);
            look::check(
                &painter,
                rect.left_center() + egui::vec2(25.0, 0.0),
                14.0,
                drawn,
                look.page,
            );
        }
    }
}

/// Where a screen leads to.
pub enum Next {
    Home,
    Settings,
    Import,
    Export,
    MoveOut,
    MoveIn,
    Change,
    Restore,
}

/// The line that is always there. Returns where it begins.
pub fn footer(ui: &mut Ui, all: egui::Rect) -> f32 {
    let look = Look::of(ui);
    let text = "Test passwords only: this vault hasn't been reviewed by outside experts yet.";
    let font = egui::FontId::proportional(13.0);
    let width = all.width() - 64.0;
    let galley = (ui.painter()).layout(text.into(), font, look.warning_text, width);
    let height = galley.size().y + 14.0;
    let rect = egui::Rect::from_min_max(egui::pos2(all.left(), all.bottom() - height), all.max);
    ui.painter().rect_filled(rect, 0.0, look.side);
    (ui.painter()).hline(rect.x_range(), rect.top(), (1.0, look.line));
    let response = ui.interact(rect, ui.scope_id().with("footer"), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Label, true, text));
    let at = rect.center() - galley.size() / 2.0 + egui::vec2(11.0, 0.0);
    let sign = egui::pos2(at.x - 16.0, rect.center().y);
    look::icon(ui.painter(), Icon::Warning, sign, 13.0, look.warning_text);
    ui.painter().galley(at, galley, look.warning_text);
    rect.top()
}

/// Shown while the vault works on something.
pub fn working(ui: &mut Ui, text: &str) {
    let time = ui.input(|input| input.time);
    let top = (ui.available_height() / 2.0 - 70.0).max(0.0);
    ui.vertical_centered(|ui| {
        ui.add_space(top);
        look::working(ui, time);
        ui.add_space(look::APART);
        look::title(ui, text);
    });
    if !motion::is_still(ui) {
        motion::go_on(ui);
    }
}

fn locked(ui: &mut Ui, desk: &mut Desk) -> Option<Next> {
    let all = ui.max_rect();
    let part = desk.arrived(ui, Arrival::Closing, CLOSING);
    let next = look::page(ui, "locked", 360.0, |ui| {
        ui.add_space(((all.height() - 400.0) / 2.0 - look::FAR).max(0.0));
        ui.vertical_centered(|ui| {
            let size = egui::Vec2::splat(2.0 * LOCK);
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            desk.lock_at = rect.center();
            let turned = 1.0 - motion::heavy(motion::step(part, 0.5, 1.0));
            if part >= 0.5 {
                look::lock(ui.painter(), rect.center(), LOCK, turned, Look::of(ui));
            }
            ui.multiply_opacity(motion::ease(motion::step(part, 0.4, 1.0)));
            ui.add_space(look::APART);
            look::heading(ui, "Your vault is locked");
            look::quiet(
                ui,
                "It locks itself after a while, so that nobody else can use it when you're away.",
            );
            if desk.has_draft {
                ui.add_space(look::NEAR);
                look::note(
                    ui,
                    Tone::Good,
                    "The login that you were editing is still here.",
                );
            }
            ui.add_space(look::APART);
            if look::wide_button(ui, Kind::Main, "Unlock").clicked() {
                desk.start(Command::Unlock, For::Unlocking, "Unlocking your vault…");
            }
            ui.add_space(look::NEAR);
            (look::link(ui, "Forgot your master password? Restore a backup").clicked())
                .then_some(Next::Restore)
        })
        .inner
    });
    let closed = motion::heavy(motion::step(part, 0.0, 0.55));
    if closed < 1.0 {
        // The edge comes in from all sides. What was behind it is gone already.
        let far = all.size().length() / 2.0;
        let radius = far + (LOCK - far) * closed;
        let look = Look::of(ui);
        let painter = ui.painter().with_clip_rect(all);
        let edge = egui::Stroke::new(look::RIM, look.iron);
        painter.circle_stroke(desk.lock_at, radius - look::RIM / 2.0, edge);
    }
    next
}

/// The top of a screen that the person can leave again. True if they want to.
pub fn header(ui: &mut Ui, text: &str) -> bool {
    let wants_back = look::icon_link(ui, Icon::Back, "Back").clicked();
    ui.add_space(look::NEAR);
    look::heading(ui, text);
    wants_back
}

/// Comes before another vault takes the place of this one.
pub fn draft_goes(ui: &mut Ui, desk: &Desk) {
    if desk.has_draft {
        look::note(
            ui,
            Tone::Warning,
            "The login that you were editing isn't saved, and this deletes what you have typed there. \
             If you can still unlock your vault, do that and save it first.",
        );
    }
}

/// What went wrong, for the person.
pub fn explain(error: &Error) -> String {
    match error {
        Error::WrongKey => "That password or code doesn't fit.".into(),
        Error::Damaged(what) => format!("Something is damaged: {what}."),
        Error::Refused(why) => sentence(why),
        Error::Locked => "The vault is locked. Unlock it and try again.".into(),
        Error::NotFound => "The file or login isn't there any more.".into(),
        Error::Unsupported(what) => format!("This computer doesn't support this: {what}."),
        Error::Io(error) => format!("The computer says: {error}."),
    }
}

pub fn explain_reply(reply: &Reply) -> Option<String> {
    match reply {
        Reply::Failed(error) => Some(explain(error)),
        Reply::InForeignBackups(files) => Some(format!(
            "It isn't deleted yet. These files or folders have it or one of its secrets too, are \
             damaged or can't be read, and may come from another vault: {}. The vault never removes \
             those. Move them to another folder or delete them yourself, and try again.",
            places(files)
        )),
        Reply::LastCopies(_) => Some(
            "It isn't deleted yet. Something else would be gone from all backups too. Delete it once \
             more to see what."
                .into(),
        ),
        _ => None,
    }
}

fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    let first = letters
        .next()
        .map(|letter| letter.to_uppercase().to_string());
    format!("{}{}.", first.unwrap_or_default(), letters.as_str())
}

/// The same code again, as the types for secrets can't be copied by accident.
pub fn again(code: &RecoveryCode) -> Option<RecoveryCode> {
    RecoveryCode::parse(code.words().reveal()).ok()
}

const NOT_USABLE: &str = "Something is wrong with your vault.";
const IS_MISSING: &str = "The vault file is missing.";

/// What the person has to hear, until they close it.
#[derive(Default)]
pub struct News {
    lines: Vec<String>,
    /// The session finds the same things at each unlock. Once is enough while it runs.
    closed: Vec<String>,
}

impl News {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn hear(&mut self, found: Result<Notices>) {
        let found = match found {
            Err(error) => return self.no_new_backup(&error),
            Ok(found) => found,
        };
        if let Some(error) = &found.no_new_backup {
            self.no_new_backup(error);
        }
        if let Some(error) = found.not_removed {
            self.unfinished(&error);
        }
        if !found.of_unknown_codes.is_empty() {
            let files = names(&found.of_unknown_codes);
            self.add(format!(
                "There are backups that your recovery code doesn't open, and they seem to be newer \
                 than this vault: {files}. Did you make a new recovery code later? Then somebody may \
                 have put an old vault in place of yours. Restore the newest backup with that code. \
                 If you didn't, they are damaged or from another vault, and you can move them to \
                 another folder."
            ));
        }
        if !found.renamed.is_empty() {
            let files = dated(&found.renamed);
            self.add(format!(
                "Somebody copied or renamed backups of your vault: {files}."
            ));
        }
        if !found.foreign.is_empty() {
            let files = names(&found.foreign);
            self.add(format!(
                "These backups fit your recovery code, but don't seem to be from this vault: {files}. \
                 They may be from your other computer, and have logins that are missing here. The vault \
                 never removes them. Restore one if you need what is in it, or move them to another \
                 folder."
            ));
        }
        if !found.foreign_of_earlier_codes.is_empty() {
            let files = names(&found.foreign_of_earlier_codes);
            self.add(format!(
                "These backups can still be opened with an older recovery code of yours, but don't seem \
                 to be from this vault: {files}. They may be from your other computer, and have \
                 logins that are missing here, so they weren't removed. If somebody else may know \
                 that code, change the passwords in them. Restore one with the older code if you need \
                 what is in it. Otherwise delete them."
            ));
        }
        if !found.unreadable.is_empty() {
            let files = names(&found.unreadable);
            self.add(format!(
                "These files in the folder for backups can't be read, so nobody can tell whether an \
                 older recovery code opens them: {files}. Move them to another folder, or delete them \
                 if you don't need them."
            ));
        }
        if !found.with_more.is_empty() {
            let files = dated(&found.with_more);
            self.add(format!(
                "These backups have something that is missing in your vault: {files}. If you haven't \
                 restored your vault, and didn't delete or change that yourself, somebody may have put \
                 an older one in place of it. If you need what is missing, restore the right one before \
                 you say in the settings that everything is there."
            ));
        }
        if found.sign_ins_do_not_fit {
            self.add(
                "Your saved sign-ins don't fit this vault, so websites don't know you for now, and new \
                 sign-ins aren't saved. Their file may be damaged, or somebody may have put their own \
                 vault in place of yours, so don't save any passwords for now. Open your vault. If your \
                 password works and everything is there, say so in the settings. Otherwise restore your \
                 newest backup."
                    .into(),
            );
        }
        if found.sign_ins_are_unreadable {
            self.add(
                "The file with your saved sign-ins can't be read, so websites don't know you for now, \
                 and new sign-ins aren't saved. If this doesn't go away when you start the browser again, \
                 something may be wrong with the vault's folder."
                    .into(),
            );
        }
        if found.device_does_not_fit {
            // It may have been repaired since they closed this.
            self.add_again(
                "A part of your key on this computer was changed or is damaged. Your vault is open now, \
                 but after you close the browser, only your recovery code would open it. You can repair \
                 this in the settings."
                    .into(),
            );
        }
        if found.vault_is_missing {
            self.add_again(format!(
                "{IS_MISSING} If it doesn't come back, restore your newest backup."
            ));
        }
        if let Some(error) = &found.not_usable {
            self.failed(NOT_USABLE, &explain(error));
        }
        if found.has_opened {
            // What these say to do could cost the sign-ins for nothing.
            let over = [NOT_USABLE, For::Unlocking.what_failed(), IS_MISSING];
            (self.lines).retain(|line| !over.iter().any(|it| line.starts_with(it)));
        }
        for path in &found.unfinished_exports {
            self.add(format!(
                "An export was interrupted. Its file may have your passwords without any protection: \
                 {}. Delete it if you don't need it.",
                places(std::slice::from_ref(path))
            ));
        }
    }

    fn no_new_backup(&mut self, error: &Error) {
        let why = explain(error);
        self.add(format!("There is no new backup of your vault. {why}"));
    }

    pub fn unfinished(&mut self, error: &Error) {
        self.add(format!(
            "Something old couldn't be removed yet, and can still be opened with an old password or \
             code. The vault tries again at the next unlock. {}",
            explain(error)
        ));
    }

    /// The person has just tried this, so they hear about it each time.
    pub fn failed(&mut self, what: &str, why: &str) {
        self.add_again(format!("{what} {why}"));
    }

    fn add_again(&mut self, line: String) {
        self.closed.retain(|closed| *closed != line);
        self.add(line);
    }

    fn add(&mut self, line: String) {
        if !self.closed.contains(&line) && !self.lines.contains(&line) {
            self.lines.push(line);
        }
    }

    pub fn close(&mut self) {
        self.closed.append(&mut self.lines);
    }

    /// Returns where the banner ends.
    fn show(&mut self, ui: &mut Ui, all: egui::Rect) -> f32 {
        if self.lines.is_empty() {
            return all.top();
        }
        let area = all.shrink2(egui::vec2(16.0, 12.0));
        let builder = egui::UiBuilder::new().id_salt("news").max_rect(area);
        // The vault below it stays usable.
        let most = area.height() / 3.0;
        let shown = ui.scope_builder(builder, |ui| self.contents(ui, most));
        shown.response.rect.bottom() + 12.0
    }

    /// The text scrolls if it's higher than `most`.
    pub fn contents(&mut self, ui: &mut Ui, most: f32) {
        look::note_with(ui, Tone::Warning, |ui, color| {
            let area = egui::ScrollArea::vertical().max_height(most);
            area.auto_shrink([false, true]).show(ui, |ui| {
                for line in &self.lines {
                    look::colored(ui, color, line);
                }
            });
            if button(ui, Kind::Quiet, "Close this message").clicked() {
                self.close();
            }
        });
    }
}

fn dated(backups: &[Backup]) -> String {
    let files = backups.iter().map(|backup| {
        let made = date::date(backup.made);
        format!("{} (made on {made})", folders::file_name(&backup.path))
    });
    files.collect::<Vec<_>>().join(", ")
}

/// With the folders that they are in.
fn places(paths: &[PathBuf]) -> String {
    let places = paths.chunk_by(|one, other| one.parent() == other.parent());
    let places = places.map(|files| {
        let folder = files[0].parent().unwrap_or(&files[0]).to_string_lossy();
        format!(
            "{} in the folder {}",
            names(files),
            Name::new(&folder).text()
        )
    });
    places.collect::<Vec<_>>().join(", ")
}

pub fn names(paths: &[PathBuf]) -> String {
    let names: Vec<_> = paths.iter().map(|path| folders::file_name(path)).collect();
    names.join(", ")
}

/// A text in a field of egui, wiped when it's done.
pub type Text = Zeroizing<String>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_that_is_edited_waits_only_for_its_own_vault() {
        for (purpose, reply, stays) in [
            (For::Creating, Reply::Declined, true),
            (For::Changing, Reply::Done, true),
            (For::Creating, Reply::Done, false),
        ] {
            let send = |_| std::sync::mpsc::sync_channel(1).1;
            let folders = Folders::in_test(std::path::Path::new("/nowhere"));
            let mut app = App::new(Box::new(send), folders, Instant::now());
            app.draft = Some(Box::default());
            app.replied(purpose, reply);
            assert_eq!(app.has_draft(), stays);
        }
    }
}
