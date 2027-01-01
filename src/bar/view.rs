//! What the bar shows and how it takes input, without the system's side of it.

use std::collections::HashMap;
use std::sync::Arc;

use constellation::connections::Connection;
use constellation::icons::Icon as SiteIcon;
use egui::accesskit::Role;
use egui::emath::GuiRounding as _;
use egui::text_selection::CCursorRange;
use egui::widgets::text_edit::TextEditState;
use egui::{
    Align2, Color32, ColorImage, CornerRadius, Event, FontId, Frame, FullOutput, Galley, Id, Key,
    Margin, Painter, PointerButton, Pos2, RawInput, Rect, Response, Sense, Shape, Stroke,
    StrokeKind, TextEdit, TextureHandle, TextureOptions, Ui, UiBuilder, Vec2, WidgetInfo, pos2,
    vec2,
};
use url::Url;

use super::look::{self, Icon, Look};
use super::motion::{self, Glide, IsStill, Tween};
use crate::settings::Settings;
use crate::shown_text::{self, Address};
use crate::tabs::Group;

/// How high the bar is, in points, and the part of it with the tabs.
pub const HEIGHT: f32 = 84.0;
/// How high the strip is that comes below it while the person looks for words in a page.
const STRIP: f32 = 44.0;
/// How high the bookmark bar is.
const MARKS: f32 = 34.0;
const WIDEST_MARK: f32 = 180.0;
/// The room above and below the suggested pages.
const EDGE: f32 = 6.0;
const TABS: f32 = 38.0;
pub const WIDEST_TAB: f32 = 220.0;
const NARROWEST_TAB: f32 = 88.0;
/// How wide and high the icon of a website is.
const ICON: f32 = 16.0;
/// How wide a pinned tab is.
const PINNED_TAB: f32 = 40.0;
/// How much room the name of a group gets.
const LONGEST_GROUP: f32 = 120.0;
/// How near to the edge a dragged tab has to be so that hidden ones come.
const REACH: f32 = 30.0;
const BUTTON: f32 = 32.0;
const HIGHEST_DRAWER: f32 = 240.0;
/// How high a suggested page is in the list below the address.
const LINE: f32 = 36.0;
/// How many pages are suggested.
pub const SUGGESTIONS: usize = 6;
/// How wide the address has to be before another button may have a text.
const ROOM_FOR_TEXT: f32 = 480.0;
/// In letters. Laying out much more would take long, and a page can have an address of any length.
const LONGEST: usize = 4096;
const FONT: FontId = FontId::proportional(15.0);
/// How hard the spring pulls that moves the tabs. One jump takes about a tenth of a second.
const PULL: f32 = 45.0;

/// What the person wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Order {
    Open(String),
    NewTab,
    /// Opens a window that keeps nothing.
    OpenPrivate,
    OpenWindow,
    ShowTab(u64),
    CloseTab(u64),
    /// Puts a tab in another place.
    MoveTab(u64, usize),
    /// Shows the menu of a tab, so far from the left.
    ShowTabMenu(u64, i32),
    PinTab(u64, bool),
    MuteTab(u64, bool),
    /// Turns off the camera and the microphone that it uses.
    StopCaptures(u64),
    /// Begins a group with this tab, and shows its form so far from the left.
    BeginGroup(u64, i32),
    /// Puts a tab in a group, or takes it out of its own.
    JoinGroup(u64, Option<u64>),
    /// Moves a group past what is before it, or after it.
    MoveGroup(u64, bool),
    /// Hides the tabs of a group, or shows them again.
    FoldGroup(u64, bool),
    /// Shows the menu of a group, so far from the left.
    ShowGroupMenu(u64, i32),
    OpenInGroup(u64),
    /// Shows its form, so far from the left.
    EditGroup(u64, i32),
    /// Gives a group this name and this color.
    KeepGroup(u64, String, usize),
    /// Its tabs stay.
    EndGroup(u64),
    CloseGroup(u64),
    /// Shows all tabs in a list, to search in it.
    ShowTabs,
    ReloadTab(u64),
    /// Opens its address once more, beside it.
    CopyTab(u64),
    /// Opens its address in a window of its own instead.
    MoveToWindow(u64),
    /// Closes all others that aren't pinned, or only those after it.
    CloseOthers(u64, bool),
    Back,
    Forward,
    Reload,
    Stop,
    /// Saves the page as a file.
    Save,
    Print,
    /// Saves the page as it would be on paper.
    SavePdf,
    /// Opens the text that the page is written in.
    ShowSource,
    /// Shows only the article of the page, or all of it again.
    Read,
    /// Lets the person type words to look for in the page.
    Search,
    /// Marks these words in the page. After that, it goes on by this many places, or to the nearest.
    Find(String, i32),
    ShowVault,
    /// Close the browser, and start its newest version.
    Update,
    /// Turn blocking off for the site in front, or on again.
    SwitchBlocking,
    FindLogins,
    /// Have a new password made up.
    MakeUpPassword,
    SaveLogin,
    ShowFiles,
    /// The person has typed this, and may want to open a page from before.
    Suggest(String),
    /// Marks the page in front, and shows its bookmark.
    Mark,
    /// Shows the bookmark with this address, to change it.
    EditMark(String),
    /// Gives a bookmark this name and this folder.
    KeepMark(String, [String; 2]),
    RemoveMark(String),
    /// Shows what can be done with a bookmark, so far from the left.
    ShowMarkMenu(String, i32),
    /// Shows the bookmarks in this folder, so far from the left.
    ShowFolder(String, i32),
    /// The menu of a folder itself.
    ShowFolderMenu(String, i32),
    EditFolder(String, i32),
    /// Without a new name, its bookmarks are in none from now on.
    RenameFolder(String, String),
    /// With all bookmarks in it. The person is asked first.
    RemoveFolder(String, i32),
    RemoveFolderNow(String),
    /// Shows what doesn't fit on the bookmark bar, from this one on.
    ShowOtherMarks(usize, i32),
    /// Shows the bookmark bar, or hides it.
    SwitchMarks,
    /// Opens it in a tab behind this one.
    OpenBehind(String),
    /// In a new tab that comes to the front.
    OpenBeside(String),
    /// Opens the tab again that was closed last, or the tabs from before the start.
    Reopen,
    ShowMenu,
    ShowHistory,
    ShowBookmarks,
    ShowSettings,
    /// Asks whether to delete what the website in front has stored.
    ForgetData,
    /// The same for all websites.
    ForgetAllData,
    /// Other programs open links here from now on.
    BecomeDefault,
    /// From now on, the browser does it like this.
    Set(Settings),
}

/// What there is to show.
#[derive(Default)]
pub struct Shown {
    pub tabs: Vec<Tab>,
    pub groups: Vec<Group>,
    /// The number of the tab in front.
    pub front: u64,
    /// Of the page in front. Only the browser process knows this for sure, so it never comes from
    /// what a page says about itself.
    pub address: Option<Url>,
    /// Of the connection that this page came through. Nothing if it isn't known.
    pub connection: Option<Connection>,
    /// How many ads and trackers were blocked in this tab. Nothing if that is turned off for the site.
    pub blocked: Option<u32>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub has_vault: bool,
    /// This window keeps nothing.
    pub is_private: bool,
    /// The page has the room of the bar, unless the person types there.
    pub is_away: bool,
    /// A newer version is ready to start.
    pub has_update: bool,
    /// The tabs come back when the browser starts again.
    pub keeps_tabs: bool,
    /// The page has a field for a saved login.
    pub can_fill: bool,
    /// The page has a field for a new password.
    pub can_make_up: bool,
    /// The person has sent a login that they can save.
    pub can_save: bool,
    /// Whether the person has saved files.
    pub has_files: bool,
    /// How much of those that arrive now is there, from 0 to 1.
    pub arriving: Option<f32>,
    /// The number of the place that the page shows, and how many have the words that the person
    /// looks for.
    pub found: Option<[u32; 2]>,
    /// Whether the person has marked this page. Nothing if it can't be marked.
    pub is_marked: Option<bool>,
    /// The bookmark bar, if the person wants it.
    pub marks: Option<Arc<[Mark]>>,
    /// What the person may want to open when they've typed this.
    pub suggested: (String, Vec<Suggestion>),
}

/// Something on the bookmark bar.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub name: String,
    /// A folder has none.
    pub address: Option<String>,
}

/// A page from before.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub address: Url,
    pub title: String,
    pub is_marked: bool,
}

pub struct Tab {
    /// No other tab ever has the same one.
    pub number: u64,
    pub name: String,
    pub is_loading: bool,
    pub icon: Option<Arc<SiteIcon>>,
    pub is_pinned: bool,
    pub sound: Sound,
    pub capture: Option<Capture>,
    /// The number of its group.
    pub group: Option<u64>,
}

/// The names of the colors that a group can have, and how they look on a light and on a dark window.
pub const GROUP_COLORS: [(&str, [Color32; 2]); 8] = [
    ("Gray", colors(0x5f686c, 0xb4bcc0)),
    ("Blue", colors(0x2b62a8, 0x8db8ec)),
    ("Red", colors(0xb23a36, 0xf09a94)),
    ("Yellow", colors(0x8a6100, 0xe8c25c)),
    ("Green", colors(0x2c7348, 0x86cfa0)),
    ("Pink", colors(0xa93a76, 0xf09cc8)),
    ("Purple", colors(0x7448ad, 0xc4a4f0)),
    ("Teal", colors(0x1b6f78, 0x7accd4)),
];

const fn colors(light: u32, dark: u32) -> [Color32; 2] {
    let [_, r, g, b] = light.to_be_bytes();
    let light = Color32::from_rgb(r, g, b);
    let [_, r, g, b] = dark.to_be_bytes();
    [light, Color32::from_rgb(r, g, b)]
}

/// The color of a group, on which `Look::page` can be read.
pub fn group_color(ui: &Ui, color: usize) -> Color32 {
    let (_, colors) = GROUP_COLORS[color % GROUP_COLORS.len()];
    colors[usize::from(ui.visuals().dark_mode)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    None,
    Heard,
    /// The person has turned it off, whether there is any or not.
    Muted,
}

/// What the pages in a tab use now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    Microphone,
    Camera,
    Both,
}

impl Capture {
    /// What all of them use together.
    pub fn all(captures: impl IntoIterator<Item = Self>) -> Option<Self> {
        let both = |one, other| if one == other { one } else { Self::Both };
        captures.into_iter().reduce(both)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::Camera => "camera",
            Self::Both => "camera and microphone",
        }
    }

    pub fn sign(self, painter: &Painter, center: Pos2, ink: Color32) {
        if self == Self::Microphone {
            microphone(painter, center, ink);
        } else {
            camera(painter, center, ink);
        }
    }
}

/// The person moves a tab or a group with the mouse.
struct Drag {
    /// Its number.
    held: u64,
    /// How far from its left end they hold it.
    grip: f32,
}

/// What the person asked about by clicking a sign beside the address.
#[derive(Clone, Copy, PartialEq)]
enum Question {
    Encryption(Connection),
    Blocking,
    /// What a private window does.
    Private,
}

impl Question {
    /// Of the sign.
    fn id(self) -> Id {
        match self {
            Self::Encryption(_) => lock(),
            Self::Blocking => shield(),
            Self::Private => Id::unique("private"),
        }
    }
}

struct Search {
    /// How far the strip has come out.
    open: Tween,
    caret: Option<Glide>,
    /// Goes to the page with the next picture.
    step: Option<i32>,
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
    icons: HashMap<u64, Drawn>,
    drag: Option<Drag>,
    /// The name of the pinned tab under the mouse, and its place.
    pub hint: Option<(String, Rect)>,
    /// How much of the tabs that aren't pinned is hidden on the left.
    scroll: f32,
    /// The same for the plate behind the tab in front.
    plate: Option<Glide>,
    caret: Option<Glide>,
    /// How far the line has come that shows that a page is loading, and how well it can be seen.
    line: Tween,
    line_ink: Tween,
    /// What the person asked, and about which site.
    asked: Option<(String, Question)>,
    /// The button below the answer.
    switch: Id,
    /// How far the answer has come out from behind the bar.
    drawer: Tween,
    /// How high it is when it's open. Zero while there is none.
    drawer_height: f32,
    /// How far down the bar can be seen, with the drawer.
    reach: f32,
    away: Tween,
    hidden: f32,
    /// Where the button for logins was the last time.
    pub login_button: Rect,
    /// The pages in the list below the address, and which one the arrow keys are at.
    suggested: Vec<Suggestion>,
    at: Option<usize>,
    /// The one under the mouse. Enter doesn't open it, because the mouse can get there by accident.
    pointed: Option<usize>,
    /// The person has changed the address, so that the list helps.
    has_typed: bool,
    list: Tween,
    /// Where the address is.
    field: Rect,
    /// How far the bookmark bar has come out. Nothing while there is none.
    marks: Option<Tween>,
    search: Option<Search>,
    /// What the person looked for the last time.
    words: String,
    /// The site that they were for, and whether it was encrypted. Others mustn't hear of them.
    words_for: Option<(String, bool)>,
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
            icons: HashMap::new(),
            drag: None,
            hint: None,
            scroll: 0.0,
            plate: None,
            caret: None,
            line: Tween::resting(1.0),
            line_ink: Tween::resting(0.0),
            asked: None,
            switch: Id::NULL,
            drawer: Tween::resting(0.0),
            drawer_height: 0.0,
            reach: HEIGHT,
            away: Tween::resting(0.0),
            hidden: 0.0,
            login_button: Rect::ZERO,
            suggested: Vec::new(),
            at: None,
            pointed: None,
            has_typed: false,
            list: Tween::resting(0.0),
            field: Rect::NOTHING,
            marks: None,
            search: None,
            words: String::new(),
            words_for: None,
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

    pub fn has_empty_address(&self) -> bool {
        self.typed.as_ref().is_some_and(String::is_empty)
    }

    /// Without what only lies over the page for a while.
    pub fn height(&self) -> f32 {
        let marks = if self.marks.is_some() { MARKS } else { 0.0 };
        HEIGHT + marks + if self.search.is_some() { STRIP } else { 0.0 }
    }

    /// Lets the person type words to look for, with the last ones selected. The page doesn't hear of
    /// those yet: it could tell by where it's scrolled to what they are.
    pub fn search(&mut self) {
        let mut state = TextEditState::default();
        let all = CCursorRange::select_all_str(&self.words);
        state.cursor.set_char_range(Some(all));
        state.store(&self.context, words());
        (self.context).memory_mut(|memory| memory.request_focus(words()));
        self.typed = None;
        self.search.get_or_insert(Search {
            open: Tween::resting(0.0),
            caret: None,
            step: None,
        });
    }

    /// Goes to the next place with the words, or to the one before.
    pub fn step(&mut self, by: i32) {
        if self.search.is_none() {
            self.search();
        }
        if let Some(search) = &mut self.search {
            search.step = (!self.words.is_empty()).then_some(by);
        }
    }

    /// How high the picture is, in points, and how much of it can be seen. The rest is still behind
    /// the bar.
    pub fn heights(&self) -> [f32; 2] {
        [self.height() + self.drawer_height, self.reach]
    }

    /// How much of the bar is above the window.
    pub fn hidden(&self) -> f32 {
        self.hidden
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
        self.has_typed = false;
        self.at = None;
        self.pointed = None;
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
        input.screen_rect = Some(all.with_max_y(HEIGHT + MARKS + STRIP + HIGHEST_DRAWER));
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
            let all = self.show_marks(ui, all, shown, &mut orders);
            let edge = Stroke::new(1.0, look.line);
            ui.painter().hline(all.x_range(), all.bottom() - 0.5, edge);
            self.show_line(ui, all, shown);
            self.show_search(ui, all, shown, &mut orders);
            let all = all.with_max_y(self.height());
            self.show_drawer(ui, all, shown, &mut orders);
            self.show_list(ui, all);
            let is_away = shown.is_away && !self.has_keyboard() && self.search.is_none();
            let away = self.away.follow(ui, f32::from(is_away), motion::CHANGE);
            self.hidden = self.reach * away;
        });
        self.front = shown.front;
        self.width = width;
        (output, orders)
    }

    fn show_tabs(&mut self, ui: &mut Ui, all: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        let look = Look::of(ui);
        let bottom = all.bottom();
        let sign = if shown.is_private {
            self.show_private(ui, all)
        } else {
            0.0
        };
        let room = all.width() - 16.0 - BUTTON - 4.0 - sign;
        let pinned = shown.tabs.iter().take_while(|tab| tab.is_pinned).count();
        let is_folded = |tab: &Tab| {
            let mut groups = shown.groups.iter();
            groups.any(|group| group.is_folded && tab.group == Some(group.number))
        };
        let others = shown.tabs[pinned..].iter();
        let others = others.filter(|tab| !is_folded(tab)).count();
        let signs: Vec<_> = (shown.groups.iter())
            .map(|group| group_width(ui, group, hidden_capture(group, shown)))
            .collect();
        let all_signs: f32 = signs.iter().sum();
        // Even many pinned ones leave some room.
        let small = (room / 2.0 / pinned.max(1) as f32).min(PINNED_TAB);
        let start = 8.0 + pinned as f32 * small;
        let rest = 8.0 + room - start;
        let width = (rest - all_signs) / others.max(1) as f32;
        let width = width.clamp(NARROWEST_TAB, WIDEST_TAB);
        let total = others as f32 * width + all_signs;
        let hidden = (total - rest).max(0.0);
        // Where they are if nobody holds one: the tabs that aren't pinned, and the signs of the groups.
        let mut slots = Vec::with_capacity(shown.tabs.len());
        let mut heads = Vec::with_capacity(shown.groups.len());
        let mut end = 0.0;
        for tab in &shown.tabs[pinned..] {
            let group = (shown.groups.iter()).position(|group| tab.group == Some(group.number));
            if let Some(group) = group
                && heads.iter().all(|(other, _)| *other != group)
            {
                heads.push((group, vec2(end, signs[group])));
                end += signs[group];
            }
            let width = if is_folded(tab) { 0.0 } else { width };
            slots.push(vec2(end, width));
            end += width;
        }
        let front = shown.tabs.iter().position(|tab| tab.number == shown.front);
        let front = front.unwrap_or(0);
        self.follow_drag(ui, shown);
        let pointer = ui.input(|input| input.pointer.latest_pos().map_or(0.0, |at| at.x));
        if let Some(drag) = &self.drag {
            // Those that are hidden come when the person drags a tab to the edge.
            let past =
                (pointer - (8.0 + room - REACH)).max(0.0) - (start + REACH - pointer).max(0.0);
            let is_pinned = shown.tabs[..pinned]
                .iter()
                .any(|tab| tab.number == drag.held);
            if past != 0.0 && hidden > 0.0 && !is_pinned {
                let passed = ui.input(|input| input.stable_dt.min(0.05));
                self.scroll += (past / REACH).clamp(-1.0, 1.0) * passed * 900.0;
                motion::go_on(ui);
            }
        } else if front >= pinned {
            // If not all of them fit, those around the one in front can be seen.
            self.scroll = slots[front - pinned].x + width / 2.0 - rest / 2.0;
        }
        self.scroll = self.scroll.clamp(0.0, hidden);

        // Everything moves along at once with the edge of the window.
        if self.width != all.width() {
            self.places.clear();
            self.plate = None;
        }
        let is_first = self.places.is_empty();
        self.places.retain(|number, _| {
            shown.tabs.iter().any(|tab| tab.number == *number)
                || shown.groups.iter().any(|group| group.number == *number)
        });
        let rect = |place: Vec2| {
            Rect::from_min_max(pos2(place.x, 6.0), pos2(place.x + place.y.max(0.0), bottom))
        };
        let left = start - self.scroll;
        // The mouse can take one a little over the ends, to get it out of a group there.
        let slack = if heads.is_empty() { 0.0 } else { width / 2.0 };
        // How far the held group is from its place.
        let mut moved = (None, 0.0);
        let mut signs_at = Vec::with_capacity(heads.len());
        for &(group, slot) in &heads {
            let number = shown.groups[group].number;
            let mut to = vec2(left + slot.x, slot.y);
            if let Some(drag) = self.drag.as_ref().filter(|drag| drag.held == number) {
                let place = slots.iter().zip(&shown.tabs[pinned..]);
                let ends = place.filter(|(_, tab)| tab.group == Some(number));
                let end = ends.map(|(slot, _)| slot.x + slot.y).next_back();
                let long = end.map_or(slot.y, |end| end - slot.x);
                let last = left + total - long;
                let at = (pointer - drag.grip)
                    .min(last.min(8.0 + room - long))
                    .max(start);
                moved = (Some(number), at - to.x);
                to.x = at;
                let near = |is_forward| {
                    let middle = neighbor(shown, pinned, &slots, &heads, number, is_forward)?;
                    Some(left + middle)
                };
                if near(false).is_some_and(|middle| at < middle) {
                    orders.push(Order::MoveGroup(number, false));
                } else if near(true).is_some_and(|middle| at + long > middle) {
                    orders.push(Order::MoveGroup(number, true));
                }
            }
            let from = if is_first { to } else { vec2(to.x, 0.0) };
            let glide = self.places.entry(number);
            let glide = glide.or_insert(Glide::resting(from, PULL));
            if moved.0 == Some(number) {
                *glide = Glide::resting(to, PULL);
            }
            signs_at.push((group, rect(glide.follow(ui, to))));
        }
        let mut plate = Rect::NOTHING;
        let mut places = Vec::with_capacity(shown.tabs.len());
        for (place, tab) in shown.tabs.iter().enumerate() {
            let mut to = if place < pinned {
                vec2(8.0 + place as f32 * small, small)
            } else {
                slots[place - pinned] + vec2(left, 0.0)
            };
            let is_held = self.drag.as_ref().filter(|drag| drag.held == tab.number);
            if let Some(drag) = is_held {
                let wanted = pointer - drag.grip;
                if place < pinned {
                    let last = 8.0 + (pinned - 1) as f32 * small;
                    to.x = wanted.min(last).max(8.0);
                    let wanted = ((to.x + small / 2.0 - 8.0) / small) as usize;
                    if wanted != place {
                        orders.push(Order::MoveTab(tab.number, wanted.min(pinned - 1)));
                    }
                } else {
                    let last = left + total - width + slack;
                    let end = last.min(8.0 + room - width + slack);
                    to.x = wanted.min(end).max(start - slack);
                    let middle = (to.x + width / 2.0 - left).max(0.0);
                    orders.extend(drop_at(shown, pinned, &slots, &heads, total, place, middle));
                }
            }
            let from = if is_first { to } else { vec2(to.x, 0.0) };
            let glide = self.places.entry(tab.number);
            let glide = glide.or_insert(Glide::resting(from, PULL));
            let goes_along = moved.0.is_some() && tab.group == moved.0;
            if goes_along {
                to.x += moved.1;
            }
            if is_held.is_some() || goes_along {
                // It stays at the mouse.
                *glide = Glide::resting(to, PULL);
            }
            places.push(rect(glide.follow(ui, to)));
            if place == front {
                if is_held.is_some() || goes_along {
                    self.plate = None;
                }
                let ground = self.plate.get_or_insert(Glide::resting(to, PULL));
                plate = rect(ground.follow(ui, to));
            }
        }

        let mut inner = ui.new_child(UiBuilder::new().max_rect(all));
        let shown_part = all.with_max_x(8.0 + room).with_min_x(8.0);
        let painter = ui.painter_at(shown_part);
        let paint_plate = || {
            let round = CornerRadius {
                nw: 9,
                ne: 9,
                ..Default::default()
            };
            painter.rect_filled(plate, round, look.page);
        };
        // The one that the person moves lies on top of the others.
        let held = self.drag.as_ref().map(|drag| drag.held);
        let held = shown.tabs.iter().position(|tab| Some(tab.number) == held);
        let all_places = (0..shown.tabs.len()).filter(|place| Some(*place) != held);
        if held.is_none() {
            paint_plate();
        }
        let icons = std::mem::take(&mut self.icons);
        self.hint = None;
        let covered = if self.scroll > 0.0 { start } else { 8.0 };
        for place in all_places.chain(held) {
            if Some(place) == held {
                paint_plate();
            }
            let tab = &shown.tabs[place];
            // Nobody can click on a tab of a folded group, or read it.
            if is_folded(tab) && places[place].width() < 1.0 {
                continue;
            }
            let covered = if place >= pinned { covered } else { 8.0 };
            inner.set_clip_rect(shown_part.with_min_x(covered));
            let icon = tab.icon.as_ref().map(|icon| {
                let last = icons.get(&tab.number).cloned();
                last.filter(|last| last.fits(ui, icon))
                    .unwrap_or_else(|| Drawn::new(ui, icon))
            });
            show_tab(
                &mut inner,
                places[place],
                tab,
                place == front,
                icon.as_ref(),
                orders,
            );
            if tab.is_pinned && held.is_none() && inner.rect_contains_pointer(places[place]) {
                self.hint = Some((tab.name.clone(), places[place]));
            }
            if let Some(icon) = icon {
                self.icons.insert(tab.number, icon);
            }
        }
        inner.set_clip_rect(shown_part.with_min_x(covered));
        for &(group, sign) in &signs_at {
            let group = &shown.groups[group];
            let tabs = shown.tabs.iter().zip(&places);
            let tabs = tabs.filter(|(tab, _)| tab.group == Some(group.number));
            let end = tabs.map(|(_, place)| place.right()).fold(0.0, f32::max);
            show_group(&mut inner, sign, end, group, shown, orders);
        }
        // Everybody has to see who watches or listens, also if there is no room for that tab.
        if hidden > 0.0 {
            let outside = shown.tabs.iter().zip(&places).filter(|(tab, place)| {
                let group = signs_at.iter();
                let group = group.filter(|(group, _)| shown.groups[*group].is_folded);
                let mut group =
                    group.filter(|(group, _)| tab.group == Some(shown.groups[*group].number));
                let place = group.next().map_or(**place, |(_, sign)| *sign);
                let seen = (covered - 1.0)..=(shown_part.right() + 1.0);
                !tab.is_pinned && !(seen.contains(&place.left()) && seen.contains(&place.right()))
            });
            let outside = outside.filter_map(|(tab, _)| Some((tab.number, tab.capture?)));
            let outside: Vec<_> = outside.collect();
            if let Some(capture) = Capture::all(outside.iter().map(|(_, capture)| *capture)) {
                // Beside the cross of the last tab.
                let place = pos2(shown_part.right() - 42.0, all.center().y + 2.0);
                ui.painter().circle_filled(place, 14.0, look.side);
                let name = format!("Show a tab that uses the {}", capture.name());
                let sign = |painter: &Painter, at, _| capture.sign(painter, at, look.danger);
                let id = Id::unique("outside");
                if small_sign_button(ui, id, place, 24.0, &name, true, sign).clicked() {
                    orders.push(Order::ShowTab(outside[0].0));
                }
            }
        }
        let end = start + total.min(rest);
        let place = pos2(end + 4.0 + BUTTON / 2.0, all.center().y + 2.0);
        let plus = sign_button(ui, place, "New tab", true, |painter, center, ink| {
            look::icon(painter, Icon::Plus, center, 14.0, ink);
        });
        if plus.clicked() {
            orders.push(Order::NewTab);
        }
    }

    /// Shows at the end of the tabs that the window is private. Returns how much room that takes.
    fn show_private(&mut self, ui: &Ui, all: Rect) -> f32 {
        let look = Look::of(ui);
        let text = ui
            .painter()
            .layout_no_wrap("Private".into(), look::strong(13.0), look.page);
        let size = text.size() + vec2(18.0, 8.0);
        let middle = pos2(all.right() - 8.0 - size.x / 2.0, all.center().y + 2.0);
        let rect = Rect::from_center_size(middle, size);
        let response = ui.interact(rect, Question::Private.id(), Sense::click());
        let painter = ui.painter();
        painter.rect_filled(rect, 7, look.text);
        painter.galley(rect.center() - text.size() / 2.0, text, look.page);
        look::focus_ring(ui, rect.expand(2.0), &response, 9);
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Private window"));
        self.hear_question(&response, String::new(), Question::Private);
        size.x + 8.0
    }

    /// Finds out which tab the person moves now.
    fn follow_drag(&mut self, ui: &Ui, shown: &Shown) {
        let all = shown.tabs.iter().map(|tab| (tab.number, tab.group));
        let groups = shown.groups.iter().map(|group| (group.number, None));
        let held = all.chain(groups).find_map(|(number, group)| {
            let response = ui.ctx().read_response(tab_id(number))?;
            if !response.dragged_by(PointerButton::Primary) {
                return None;
            }
            // Its only tab takes the group along.
            let count = shown.tabs.iter().filter(|tab| tab.group == group).count();
            let held = group.filter(|_| count == 1).unwrap_or(number);
            Some((held, ui.ctx().read_response(tab_id(held))?.rect.left()))
        });
        let last = self.drag.take();
        self.drag = held.and_then(|(held, left)| {
            let last = last.filter(|last| last.held == held);
            last.or_else(|| {
                let start = ui.input(|input| input.pointer.press_origin())?;
                let grip = start.x - left;
                Some(Drag { held, grip })
            })
        });
    }

    fn show_row(&mut self, ui: &mut Ui, all: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        let mut place = pos2(all.left() + 8.0 + BUTTON / 2.0, all.center().y);
        let has_page = shown.address.is_some();
        let again: (_, _, _, Sign) = if is_loading(shown) {
            ("Stop", true, Order::Stop, stop)
        } else {
            ("Reload", has_page, Order::Reload, reload)
        };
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
            again,
        ];
        for (name, is_enabled, order, sign) in buttons {
            if sign_button(ui, place, name, is_enabled, sign).clicked() {
                orders.push(order);
            }
            place.x += BUTTON + 2.0;
        }
        let left = place.x - BUTTON / 2.0 + 6.0;
        place.x = all.right() - 8.0 - BUTTON / 2.0;
        let menu = sign_button(ui, place, "Menu", true, |painter, at, ink| {
            for y in [-5.0, 0.0, 5.0] {
                painter.circle_filled(at + vec2(0.0, y), 1.6, ink);
            }
        });
        if menu.clicked() {
            orders.push(Order::ShowMenu);
        }
        // The menu has it too, and the address needs the room.
        if all.width() > 480.0 {
            place.x -= BUTTON + 2.0;
            let vault = sign_button(ui, place, "Vault", shown.has_vault, |painter, at, ink| {
                look::icon(painter, Icon::Key, at, 16.0, ink);
            });
            if vault.clicked() {
                orders.push(Order::ShowVault);
            }
        }
        let id = Id::unique("room for downloads");
        let come = f32::from(u8::from(shown.has_files));
        let come = motion::follow(ui, id, come, motion::CHANGE);
        place.x -= (BUTTON + 2.0) * come;
        let mut right = place.x - BUTTON / 2.0 - 6.0;
        if shown.has_update {
            let update = update_button(
                ui,
                pos2(right, place.y),
                right - left > ROOM_FOR_TEXT,
                shown.keeps_tabs,
            );
            right = update.rect.left() - 6.0;
            if update.clicked() {
                orders.push(Order::Update);
            }
        }
        let mut end = pos2(right + 4.0, place.y);
        self.show_offers(ui, left, &mut end, shown, orders);
        let field = Rect::from_min_max(
            pos2(left, all.top() + 5.0),
            pos2((end.x - 4.0).max(left), all.bottom() - 6.0),
        );
        if shown.has_files && come == 1.0 && show_files_button(ui, place, shown.arriving) {
            orders.push(Order::ShowFiles);
        }
        if self.typed.is_none() {
            self.show_address(ui, field, shown, orders);
        }
        // Also right after the click, so that no letter goes to the page.
        if self.typed.is_some() {
            self.show_field(ui, field, shown, orders);
        }
    }

    /// Shows the buttons for logins, from `end` to the left, and moves `end` there. `start` is where the
    /// address begins. In a narrow window they have pictures instead of words, or aren't there at all
    /// if the site couldn't be read any more.
    fn show_offers(
        &mut self,
        ui: &Ui,
        start: f32,
        end: &mut Pos2,
        shown: &Shown,
        orders: &mut Vec<Order>,
    ) {
        let can_make_up = shown.can_make_up && !shown.can_fill;
        let offers: [(_, _, _, Sign); 3] = [
            // Stays where it is when a page takes the other one away.
            ("Save login", shown.can_save, Order::SaveLogin, tray),
            ("Fill in login", shown.can_fill, Order::FindLogins, form),
            // Otherwise the list has it.
            ("New password", can_make_up, Order::MakeUpPassword, form),
        ];
        let offers = offers.into_iter().filter(|(_, is_there, ..)| *is_there);
        let offers: Vec<_> = offers
            .map(|(name, _, order, sign)| (WordButton::new(ui, name), order, sign))
            .collect();
        let room = end.x - start;
        let words: f32 = offers.iter().map(|(button, ..)| button.size.x + 4.0).sum();
        let has_words = room - words > 324.0;
        // The warning needs more room than the lock.
        let is_secure = (shown.address.as_ref()).is_none_or(|url| Address::of(url).is_secure);
        let least = if is_secure { 160.0 } else { 220.0 };
        for (button, order, sign) in offers {
            let width = if has_words { button.size.x } else { BUTTON };
            if end.x - width - start < least {
                break;
            }
            let center = *end - vec2(width / 2.0, 0.0);
            let is_fill = order == Order::FindLogins;
            let response = if has_words {
                button.show(ui, center)
            } else {
                sign_button(ui, center, button.name, true, sign)
            };
            if response.clicked() {
                orders.push(order);
            }
            if is_fill {
                self.login_button = response.rect;
            }
            end.x -= width + 4.0;
        }
    }

    /// Shows whose page is in front. The site always fits, whatever else its owner puts around it.
    fn show_address(&mut self, ui: &mut Ui, rect: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        let look = Look::of(ui);
        let address = shown.address.as_ref();
        let id = ui.make_persistent_id("address");
        look::field_frame(ui, rect, false, false);
        let lock = self.show_lock(ui, rect, shown);
        let response = ui
            .interact(rect, id, Sense::focusable_noninteractive())
            .on_hover_cursor(egui::CursorIcon::Text);
        let star = self.show_star(ui, rect, shown, orders);
        // After the address, so that the Tab key leads from it to the button in the drawer.
        let shield = self.show_shield(ui, rect, shown);
        // Not a click, because its end would take the selection from the field that comes here.
        let mut signs = [lock, shield, star].into_iter().flatten();
        let is_on_sign = signs.any(|sign| ui.rect_contains_pointer(sign));
        let is_pressed = response.contains_pointer()
            && !is_on_sign
            && ui.input(|input| input.pointer.button_pressed(PointerButton::Primary));
        if is_pressed || response.gained_focus() {
            self.edit(&shown_text::to_edit(address));
            return;
        }
        let mut inside = rect.shrink2(vec2(12.0, 0.0));
        if let Some(sign) = star.or(shield) {
            inside.max.x = sign.left() - 5.0;
        }
        let painter = ui.painter_at(inside);
        let Some(address) = address.map(Address::of) else {
            draw_hint(ui, &painter, inside, HINT);
            return;
        };
        let text = format!("{}{}{}", address.before, address.site, address.after);
        response.widget_info(|| {
            let mut name = format!("Address: {text}");
            if !address.is_secure {
                name += ", not secure";
            }
            WidgetInfo::labeled(Role::Button, true, name)
        });
        let has_room = has_room(rect);
        if !address.is_secure {
            let galley = painter.layout_no_wrap(
                "Not secure".into(),
                FontId::proportional(13.0),
                look.warning_text,
            );
            let before = if has_room { 23.0 } else { 7.0 };
            let size = galley.size() + vec2(before + 7.0, 6.0);
            let left = rect.left_center() + vec2(6.0, -size.y / 2.0);
            let tile = Rect::from_min_size(left, size);
            ui.painter().rect_filled(tile, 5, look.warning_fill);
            if has_room {
                let lock = tile.left_center() + vec2(13.0, 0.0);
                open_lock(ui.painter(), lock, look.warning_text);
            }
            ui.painter()
                .galley(tile.min + vec2(before, 3.0), galley, look.warning_text);
            inside.min.x = tile.right() + 8.0;
        } else if let Some(lock) = lock {
            inside.min.x = lock.right() + 5.0;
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

    fn show_field(&mut self, ui: &mut Ui, rect: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        let Some(typed) = &self.typed else { return };
        self.field = rect;
        let (suggested_for, suggested) = &shown.suggested;
        if !self.has_typed {
            self.suggested.clear();
        } else if suggested_for == typed {
            self.suggested.clone_from(suggested);
        }
        // A press, because the field and with it the list are gone at its end.
        let pressed = ui.input(|input| {
            let is_pressed = input.pointer.button_pressed(PointerButton::Primary);
            input.pointer.interact_pos().filter(|_| is_pressed)
        });
        if let Some(line) = pressed.and_then(|at| self.line_at(at)) {
            orders.push(Order::Open(self.suggested[line].address.to_string()));
            self.leave();
            return;
        }
        let Some(typed) = &mut self.typed else { return };
        let before = typed.clone();
        let response = show_text(ui, rect, field(), typed, &mut self.caret, ["Address", HINT]);
        let (is_entered, is_ended) = (is_pressed(ui, Key::Enter), is_pressed(ui, Key::Escape));
        if *typed != before {
            self.has_typed = true;
            self.at = None;
            self.pointed = None;
            orders.push(Order::Suggest(typed.clone()));
        }
        let count = self.suggested.len();
        // Above the first and below the last one is what the person has typed.
        if is_pressed(ui, Key::ArrowDown) {
            self.at = self.at.map_or(0, |at| at + 1).into();
        } else if is_pressed(ui, Key::ArrowUp) {
            self.at = self.at.map_or(count.checked_sub(1), |at| at.checked_sub(1));
        }
        self.at = self.at.filter(|at| *at < count);
        // An input method uses the Enter key too, and then the field keeps the keyboard.
        if response.lost_focus() && is_entered && !typed.trim().is_empty() {
            let chosen = self.at.map(|at| self.suggested[at].address.to_string());
            orders.push(Order::Open(chosen.unwrap_or(std::mem::take(typed))));
        }
        if self.typed_in_click && ui.input(|input| input.pointer.any_click()) {
            self.typed_in_click = false;
            response.request_focus();
        }
        // Not `response.has_focus`, which is also over while the person is in another window.
        let has_focus = ui.memory(|memory| memory.has_focus(field()));
        if is_ended || !has_focus {
            let address = shown_text::to_edit(shown.address.as_ref());
            let is_changed = self.typed.take().is_some_and(|typed| typed != address);
            // What the person types next isn't for the page. Only a second Escape leads there.
            if is_ended && is_changed {
                self.edit(&address);
            }
            ui.request_repaint();
        }
    }

    /// The strip below the bar where the person looks for words in the page. The page starts below it,
    /// so that it covers none of them.
    fn show_search(&mut self, ui: &mut Ui, bar: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        let Some(search) = &mut self.search else {
            return;
        };
        let look = Look::of(ui);
        let all = Rect::from_min_size(bar.left_bottom(), vec2(bar.width(), STRIP));
        ui.painter().rect_filled(all, 0, look.side);
        let edge = Stroke::new(1.0, look.line);
        ui.painter().hline(all.x_range(), all.bottom() - 0.5, edge);
        let mut inner = ui.new_child(UiBuilder::new().id_salt("search").max_rect(all));
        inner.set_clip_rect(all.with_max_y(all.bottom() - 1.0));
        let ui = &mut inner;
        let open = search.open.follow(ui, 1.0, motion::CHANGE);
        let row = all.translate(vec2(0.0, (open - 1.0) * STRIP));

        let left = row.left() + 8.0;
        let buttons = 3.0 * (BUTTON + 2.0);
        let width = (row.width() - buttons - 120.0).clamp(80.0, 340.0);
        let field = Rect::from_min_size(pos2(left, row.top() + 5.0), vec2(width, STRIP - 11.0));
        let site = shown.address.as_ref().map(Address::of);
        let site = site.map(|address| (address.site, address.is_secure));
        if self.words_for != site {
            self.words_for = site;
            if !self.words.is_empty() {
                self.words.clear();
                search.step = None;
                orders.push(Order::Find(String::new(), 0));
            }
        }
        let before = self.words.clone();
        let names = ["Words to find in this page", "Find in this page"];
        let response = show_text(
            ui,
            field,
            words(),
            &mut self.words,
            &mut search.caret,
            names,
        );
        if self.words != before {
            search.step = Some(0);
        }
        let mut is_ended = shown.front != self.front;
        if response.lost_focus() {
            is_ended |= is_pressed(ui, Key::Escape);
            if is_pressed(ui, Key::Enter) {
                let is_back = ui.input(|input| input.modifiers.shift);
                search.step = Some(if is_back { -1 } else { 1 });
                response.request_focus();
            }
        }

        let count = match shown.found.filter(|_| !self.words.is_empty()) {
            Some([_, 0]) => "Not found".into(),
            Some([number, count]) => format!("{number} of {count}"),
            None => String::new(),
        };
        let mut place = pos2(field.right() + 12.0, field.center().y);
        let font = FontId::proportional(13.5);
        let galley = ui.painter().layout_no_wrap(count.clone(), font, look.muted);
        // The buttons stay where they are while the numbers change.
        let room = galley.size().x.max(78.0);
        let at = place - vec2(0.0, galley.size().y / 2.0);
        let count_rect = Rect::from_min_size(at, galley.size());
        ui.interact(count_rect, words().with("count"), Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Status, true, &count));
        ui.painter().galley(at, galley, look.muted);
        place.x += room + BUTTON / 2.0;
        let can_step = shown.found.is_some_and(|[_, count]| count > 0);
        let buttons: [(_, _, Sign, _); 3] = [
            ("Previous place", can_step, up, Some(-1)),
            ("Next place", can_step, down, Some(1)),
            ("Close search", true, cross, None),
        ];
        for (name, is_enabled, sign, step) in buttons {
            if sign_button(ui, place, name, is_enabled, sign).clicked() {
                match step {
                    Some(step) => {
                        search.step = Some(step);
                        response.request_focus();
                    }
                    None => is_ended = true,
                }
            }
            place.x += BUTTON + 2.0;
        }

        if is_ended {
            self.search = None;
            orders.push(Order::Find(String::new(), 0));
            if self.typed.is_none() {
                self.leave();
            }
        } else if let Some(step) = search.step.take() {
            orders.push(Order::Find(self.words.clone(), step));
        }
    }

    fn line(&self, number: usize) -> Rect {
        let top = self.height() + EDGE + number as f32 * LINE;
        Rect::from_x_y_ranges(self.field.x_range(), top..=top + LINE)
    }

    /// The suggestion in this place, if all of it can be seen.
    fn line_at(&self, at: Pos2) -> Option<usize> {
        (0..self.suggested.len()).find(|line| {
            let rect = self.line(*line);
            rect.contains(at) && rect.bottom() <= self.reach
        })
    }

    /// The pages that the person may want, over the page in front.
    fn show_list(&mut self, ui: &Ui, all: Rect) {
        let is_open = self.typed.is_some() && self.has_typed && !self.suggested.is_empty();
        let height = if is_open {
            self.suggested.len() as f32 * LINE + 2.0 * EDGE
        } else {
            0.0
        };
        let height = self.list.follow(ui, height, motion::CHANGE);
        if height == 0.0 {
            return;
        }
        // Always the same, so that the picture doesn't change its size while the list moves.
        self.drawer_height = SUGGESTIONS as f32 * LINE + 2.0 * EDGE;
        self.reach = all.bottom() + height;
        let look = Look::of(ui);
        let ground = Rect::from_min_size(all.left_bottom(), vec2(all.width(), self.drawer_height));
        ui.painter().rect_filled(ground, 0, look.page);
        let pointer = ui.input(|input| {
            let moves = input.pointer.delta() != Vec2::ZERO;
            input.pointer.latest_pos().filter(|_| moves)
        });
        if let Some(at) = pointer.filter(|_| is_open) {
            self.pointed = self.line_at(at);
        }
        for (number, suggestion) in self.suggested.iter().enumerate() {
            let is_at = self.at == Some(number);
            let is_pointed = self.pointed == Some(number);
            show_suggestion(ui, self.line(number), suggestion, is_at, is_pointed);
        }
        let edge = Stroke::new(1.0, look.line);
        ui.painter().hline(all.x_range(), self.reach - 0.5, edge);
    }

    /// Returns where the star is, if the page can be marked.
    fn show_star(
        &self,
        ui: &Ui,
        field: Rect,
        shown: &Shown,
        orders: &mut Vec<Order>,
    ) -> Option<Rect> {
        let is_marked = shown.is_marked.filter(|_| has_room(field))?;
        let name = if is_marked {
            "Edit bookmark"
        } else {
            "Add bookmark"
        };
        let has_shield = shown.address.as_ref().is_some_and(is_from_web);
        let away = if has_shield { 44.0 } else { 18.0 };
        let center = field.right_center() - vec2(away, 0.0);
        let accent = Look::of(ui).accent;
        let sign = |painter: &Painter, at, ink| {
            star(painter, at, if is_marked { accent } else { ink }, is_marked);
        };
        let id = Id::unique("star");
        let response = small_sign_button(ui, id, center, 26.0, name, true, sign);
        if response.clicked() {
            orders.push(Order::Mark);
            response.surrender_focus();
        }
        Some(response.rect)
    }

    /// Shows the bookmark bar below the rest. Returns where all of it is then.
    fn show_marks(
        &mut self,
        ui: &mut Ui,
        all: Rect,
        shown: &Shown,
        orders: &mut Vec<Order>,
    ) -> Rect {
        let Some(marks) = &shown.marks else {
            self.marks = None;
            return all;
        };
        let look = Look::of(ui);
        let whole = all.with_max_y(all.bottom() + MARKS);
        let row = whole.with_min_y(all.bottom());
        ui.painter().rect_filled(row, 0, look.page);
        // It's there at once if the browser starts with it.
        let rest = if self.width == 0.0 { 1.0 } else { 0.0 };
        let open = self.marks.get_or_insert(Tween::resting(rest));
        let open = open.follow(ui, 1.0, motion::CHANGE);
        let mut inner = ui.new_child(UiBuilder::new().id_salt("marks").max_rect(row));
        inner.set_clip_rect(row);
        let row = row.translate(vec2(0.0, (open - 1.0) * MARKS));
        let ui = &mut inner;
        let font = FontId::proportional(13.5);
        if marks.is_empty() {
            let hint = "The pages that you mark with the star show up here.";
            let at = row.left_center() + vec2(16.0, -2.0);
            ui.painter()
                .text(at, Align2::LEFT_CENTER, hint, font, look.muted);
            return whole;
        }
        let end = row.right() - 8.0;
        let mut left = row.left() + 8.0;
        for (number, mark) in marks.iter().enumerate() {
            let name = look::readable(ui, &mark.name).into_owned();
            let is_folder = mark.address.is_none();
            let sign = if is_folder { 22.0 } else { 0.0 };
            let galley = ui.painter().layout_no_wrap(name, font.clone(), look.text);
            let words = galley.size().x.min(WIDEST_MARK);
            let width = words + sign + 18.0;
            let is_last = number + 1 == marks.len();
            let more = if is_last { 0.0 } else { BUTTON };
            if left + width + more > end {
                let center = pos2(left + BUTTON / 2.0, row.center().y - 2.0);
                let id = Id::unique("more bookmarks");
                let more =
                    small_sign_button(ui, id, center, 26.0, "More bookmarks", true, double_arrow);
                if more.clicked() {
                    more.surrender_focus();
                    orders.push(Order::ShowOtherMarks(number, left as i32));
                }
                break;
            }
            let rect = Rect::from_min_size(pos2(left, row.top() + 2.0), vec2(width, 26.0));
            let id = Id::unique(("mark", number));
            let response = ui.interact(rect, id, Sense::click());
            let hovered = f32::from(u8::from(response.hovered()));
            let hovered = motion::follow(ui, id, hovered, motion::HOVER);
            let ground = look.quiet_hovered.gamma_multiply(hovered);
            ui.painter().rect_filled(rect, 7, ground);
            if is_folder {
                folder(
                    ui.painter(),
                    rect.left_center() + vec2(18.0, 0.0),
                    look.muted,
                );
            }
            let inside = rect.with_min_x(rect.left() + 9.0 + sign);
            let inside = inside.with_max_x(inside.left() + words);
            let at = pos2(inside.left(), rect.center().y - galley.size().y / 2.0);
            let is_cut = galley.size().x > words;
            ui.painter_at(inside).galley(at, galley, look.text);
            if is_cut {
                let ground = look.page.lerp_to_gamma(look.quiet_hovered, hovered);
                fade_out(ui.painter(), inside, ground);
            }
            look::focus_ring(ui, rect.shrink(1.0), &response, 6);
            response.widget_info(|| {
                let role = if is_folder { Role::Button } else { Role::Link };
                WidgetInfo::labeled(role, true, &mark.name)
            });
            let at = rect.left() as i32;
            let behind = ui.input(|input| input.modifiers.command);
            let is_clicked = response.clicked();
            match &mark.address {
                None if is_clicked => orders.push(Order::ShowFolder(mark.name.clone(), at)),
                None if response.secondary_clicked() => {
                    orders.push(Order::ShowFolderMenu(mark.name.clone(), at));
                }
                Some(address) if response.secondary_clicked() => {
                    orders.push(Order::ShowMarkMenu(address.clone(), at));
                }
                Some(address) if response.middle_clicked() || is_clicked && behind => {
                    orders.push(Order::OpenBehind(address.clone()));
                }
                Some(address) if is_clicked => orders.push(Order::Open(address.clone())),
                _ => {}
            }
            if is_clicked {
                response.surrender_focus();
            }
            left += width + 2.0;
        }
        whole
    }

    /// Returns where the lock is, if the page was encrypted.
    fn show_lock(&mut self, ui: &Ui, field: Rect, shown: &Shown) -> Option<Rect> {
        let connection = shown.connection?;
        let address = shown.address.as_ref().map(Address::of)?;
        if !address.is_secure {
            return None;
        }
        let center = field.left_center() + vec2(18.0, 0.0);
        let look = Look::of(ui);
        let blue = post_quantum(ui.visuals().dark_mode);
        let name = name(connection);
        let sign = |painter: &Painter, at, _| match connection {
            Connection::Encrypted => look::icon(painter, Icon::Lock, at, 14.0, look.good_text),
            Connection::PostQuantum => lattice_lock(painter, at, blue),
        };
        let response = small_sign_button(ui, lock(), center, 26.0, name, true, sign);
        self.hear_question(&response, address.site, Question::Encryption(connection));
        Some(response.rect)
    }

    /// Returns where the shield is, if there is one.
    fn show_shield(&mut self, ui: &Ui, field: Rect, shown: &Shown) -> Option<Rect> {
        let address = shown.address.as_ref().filter(|it| is_from_web(it))?;
        if !has_room(field) {
            return None;
        }
        let center = field.right_center() - vec2(18.0, 0.0);
        let is_on = shown.blocked.is_some();
        let name = if is_on {
            "Ads and trackers are blocked"
        } else {
            "Ads and trackers are not blocked"
        };
        let sign = |painter: &Painter, at, ink| draw_shield(painter, at, ink, is_on);
        let response = small_sign_button(ui, shield(), center, 26.0, name, true, sign);
        self.hear_question(&response, Address::of(address).site, Question::Blocking);
        Some(response.rect)
    }

    fn hear_question(&mut self, sign: &Response, site: String, question: Question) {
        if sign.clicked() {
            if self.asked.is_some() && sign.has_focus() {
                sign.surrender_focus();
            } else {
                self.asked = Some((site, question));
                sign.request_focus();
            }
        }
    }

    /// Answers below the bar what the person asked, over the page. It goes away with the keyboard,
    /// such as after a click somewhere else.
    fn show_drawer(&mut self, ui: &mut Ui, all: Rect, shown: &Shown, orders: &mut Vec<Order>) {
        // An empty tab has room to say it.
        let is_first = shown.is_private && shown.address.is_none();
        if is_first && self.asked.is_none() {
            self.asked = Some((String::new(), Question::Private));
        }
        let is_same = |(site, question): &(String, Question)| {
            let is_true = match question {
                Question::Private => return shown.is_private,
                Question::Encryption(connection) => shown.connection == Some(*connection),
                Question::Blocking => shown.address.as_ref().is_some_and(is_from_web),
            };
            is_true && (shown.address.as_ref()).is_some_and(|it| Address::of(it).site == *site)
        };
        // An answer about another page would be a wrong one.
        if !self.asked.as_ref().is_some_and(is_same) {
            if let Some((_, question)) = self.asked.take() {
                // The next page has the keyboard, whether it has such a sign or not.
                ui.memory_mut(|memory| {
                    memory.surrender_focus(question.id());
                    memory.surrender_focus(self.switch);
                });
            }
            self.drawer = Tween::resting(0.0);
        }
        let focused = ui.memory(|memory| memory.focused());
        let is_open = (self.asked.as_ref())
            .is_some_and(|(_, it)| focused.is_some_and(|id| [it.id(), self.switch].contains(&id)))
            || is_first;
        let open = f32::from(u8::from(is_open));
        let open = self.drawer.follow(ui, open, motion::CHANGE);
        if open == 0.0 && !is_open {
            self.asked = None;
        }
        let Some((site, question)) = &self.asked else {
            (self.drawer_height, self.reach) = (0.0, all.bottom());
            return;
        };
        let (answer, button) = match question {
            Question::Private => (PRIVATE.to_owned(), None),
            Question::Encryption(connection) => {
                let button = ("Delete the data of this website".into(), Order::ForgetData);
                (blurb(*connection).to_owned(), Some(button))
            }
            Question::Blocking => {
                let turn = if shown.blocked.is_some() { "off" } else { "on" };
                let button = format!("Turn {turn} for this site");
                let button = (button, Order::SwitchBlocking);
                (count_blurb(site, shown.blocked), Some(button))
            }
        };
        let look = Look::of(ui);
        let left = 126.0;
        let painter = ui.painter().clone();
        let text = painter.layout(
            answer.clone(),
            FontId::proportional(14.0),
            look.text,
            (all.width() - left - 16.0).clamp(100.0, 860.0),
        );
        let top = text.size().y + 24.0;
        let below = if button.is_some() { 46.0 } else { 0.0 };
        self.drawer_height = (top + below).min(HIGHEST_DRAWER).ceil();
        let size = vec2(all.width(), self.drawer_height);
        let drawer = Rect::from_min_size(all.left_bottom(), size);
        ui.interact(drawer, lock().with("answer"), Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, &answer));
        painter.rect_filled(drawer, 0, look.page);
        painter.galley(drawer.min + vec2(left, 12.0), text, look.text);
        if let Some((button, order)) = button {
            let place = drawer.with_min_x(drawer.left() + left);
            let place = place.with_min_y(drawer.top() + top);
            let mut inner = ui.new_child(UiBuilder::new().id_salt("switch").max_rect(place));
            let response = look::button(&mut inner, look::Kind::Quiet, &button);
            self.switch = response.id;
            if response.clicked() {
                orders.push(order);
                response.surrender_focus();
            }
        }
        // The rest of it is still behind the bar.
        self.reach = all.bottom() + self.drawer_height * open;
        let edge = Stroke::new(1.0, look.line);
        painter.hline(all.x_range(), self.reach - 0.5, edge);
    }

    /// The line at the bottom goes most of the way while a page loads, and the rest once it's there.
    fn show_line(&mut self, ui: &Ui, all: Rect, shown: &Shown) {
        let is_loading = is_loading(shown);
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

/// A certificate still has an older signature, so this only speaks for the encryption.
fn name(connection: Connection) -> &'static str {
    match connection {
        Connection::Encrypted => "Normal encryption",
        Connection::PostQuantum => "Post-quantum encryption",
    }
}

fn blurb(connection: Connection) -> &'static str {
    match connection {
        Connection::Encrypted => {
            "This website uses normal encryption. Nobody on the way can read or change what you \
             send and receive."
        }
        Connection::PostQuantum => {
            "This website uses post-quantum encryption. Not even a future quantum computer should \
             be able to read what you send and receive."
        }
    }
}

/// It promises no more than there is.
const PRIVATE: &str = "This window is private. When you close it, it forgets the pages you visited, \
     cookies and sign-ins. Files that you download stay. Websites, your internet provider and whoever \
     runs your network can still see what you do. Saved passwords and bookmarks aren't available \
     here.";

fn count_blurb(site: &str, blocked: Option<u32>) -> String {
    match blocked {
        None => format!(
            "Ads and trackers are not blocked on {site}. The settings list all such websites."
        ),
        Some(0) => "Ads and trackers are blocked. There were none in this tab yet.".into(),
        Some(1) => "1 ad or tracker was blocked in this tab.".into(),
        Some(count) => format!("{count} ads and trackers were blocked in this tab."),
    }
}

fn is_from_web(address: &Url) -> bool {
    matches!(address.scheme(), "http" | "https")
}

/// The site comes first in a narrow window.
fn has_room(field: Rect) -> bool {
    field.width() > 320.0
}

/// The text field with the address.
fn field() -> Id {
    Id::unique("typed address")
}

fn lock() -> Id {
    Id::unique("lock")
}

fn shield() -> Id {
    Id::unique("shield")
}

fn show_suggestion(ui: &Ui, rect: Rect, suggestion: &Suggestion, is_at: bool, is_pointed: bool) {
    let look = Look::of(ui);
    // Only the one that Enter opens stands out clearly.
    let ground = if is_at {
        look.quiet_hovered
    } else if is_pointed {
        look.page.lerp_to_gamma(look.quiet_hovered, 0.4)
    } else {
        look.page
    };
    let address = shown_text::link(&suggestion.address);
    let title = look::readable(ui, &suggestion.title).into_owned();
    ui.interact(
        rect,
        Id::unique(("suggestion", rect.top() as i32)),
        Sense::hover(),
    )
    .widget_info(|| {
        let name = format!("{title}, {address}");
        WidgetInfo::selected(Role::ListBoxOption, true, is_at, name)
    });
    let plate = rect.shrink2(vec2(0.0, 1.0));
    ui.painter().rect_filled(plate, 7, ground);
    let sign = rect.left_center() + vec2(18.0, 0.0);
    if suggestion.is_marked {
        star(ui.painter(), sign, look.accent, true);
    } else {
        clock(ui.painter(), sign, look.muted);
    }
    let inside = rect
        .with_min_x(rect.left() + 36.0)
        .with_max_x(rect.right() - 12.0);
    let lay_out = |text: String, color| ui.painter().layout_no_wrap(text, FONT, color);
    // Returns where the next one begins.
    let show = |text: String, color, left: f32, room: f32| {
        let galley = lay_out(text, color);
        let end = (left + galley.size().x.min(room)).min(inside.right());
        let part = Rect::from_x_y_ranges(left..=end, rect.y_range());
        let painter = ui.painter_at(part);
        let at = pos2(left, rect.center().y - galley.size().y / 2.0);
        let is_cut = left + galley.size().x > end + 0.5;
        painter.galley(at, galley, color);
        if is_cut {
            fade_out(&painter, part, ground);
        }
        end + 12.0
    };
    // The title is the page's own words, so there is always room for the address.
    let left = if title.is_empty() {
        inside.left()
    } else {
        show(title, look.text, inside.left(), inside.width() * 0.55)
    };
    let room = inside.right() - left;
    let fits = |text: &str| lay_out(text.into(), look.muted).size().x <= room;
    show(shown_text::fit_link(&address, fits), look.muted, left, room);
}

/// The text field with the words that the person looks for.
fn words() -> Id {
    Id::unique("words to find")
}

const HINT: &str = "Search or type an address";

fn is_pressed(ui: &Ui, wanted: Key) -> bool {
    let is_it =
        |event: &Event| matches!(event, Event::Key { key, pressed: true, .. } if *key == wanted);
    ui.input(|input| input.events.iter().any(is_it))
}

/// A text field with a caret that glides. It has a name, and a hint while it's empty.
fn show_text(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    text: &mut String,
    caret: &mut Option<Glide>,
    [name, hint]: [&str; 2],
) -> Response {
    look::field_frame(ui, rect, ui.memory(|memory| memory.has_focus(id)), false);
    let inside = rect.shrink2(vec2(12.0, 0.0));
    let mut inner = ui.new_child(UiBuilder::new().max_rect(inside));
    let height = ui.fonts_mut(|fonts| fonts.row_height(&FONT));
    let above = ((rect.height() - height) / 2.0).round() as i8;
    let edit = TextEdit::singleline(text)
        .id(id)
        .font(FONT)
        .frame(Frame::new().inner_margin(Margin::symmetric(0, above)))
        .char_limit(LONGEST)
        .desired_width(inside.width());
    let output = edit.show(&mut inner);
    let response = output.response.response.accessible_name(name);
    if text.is_empty() {
        draw_hint(ui, &ui.painter_at(inside), inside, hint);
    }
    if let Some(range) = output.cursor_range.filter(|_| response.has_focus()) {
        let at = output.galley.pos_from_cursor(range.primary).center();
        let at = output.galley_pos + (at - output.galley.rect.left_top());
        let painter = ui.painter_at(rect.shrink(2.0));
        look::caret(ui, &painter, rect.min, at, caret);
    }
    response
}

fn draw_hint(ui: &Ui, painter: &Painter, inside: Rect, text: &str) {
    let color = Look::of(ui).muted;
    painter.text(inside.left_center(), Align2::LEFT_CENTER, text, FONT, color);
}

/// An icon with as many pixels as it takes on this screen.
#[derive(Clone)]
struct Drawn {
    icon: Arc<SiteIcon>,
    side: usize,
    picture: TextureHandle,
}

impl Drawn {
    fn side(ui: &Ui) -> usize {
        (ICON * ui.pixels_per_point()).round() as usize
    }

    fn new(ui: &Ui, icon: &Arc<SiteIcon>) -> Self {
        let side = Self::side(ui);
        let pixels = icon.with_side(side).into_iter().map(|[r, g, b, a]| {
            // Nothing can be brighter than its alpha, whatever the page says.
            Color32::from_rgba_premultiplied(r.min(a), g.min(a), b.min(a), a)
        });
        let picture = ColorImage::new([side, side], pixels.collect());
        Self {
            icon: icon.clone(),
            side,
            picture: ui.load_texture("icon", picture, TextureOptions::NEAREST),
        }
    }

    fn fits(&self, ui: &Ui, icon: &Arc<SiteIcon>) -> bool {
        self.side == Self::side(ui) && Arc::ptr_eq(&self.icon, icon)
    }

    fn show(&self, painter: &Painter, middle: Pos2, ink: f32) {
        let scale = painter.pixels_per_point();
        let side = Vec2::splat(self.side as f32 / scale);
        let corner = (middle - side / 2.0).round_to_pixels(scale);
        let all = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let ink = Color32::WHITE.gamma_multiply(ink);
        painter.image(
            self.picture.id(),
            Rect::from_min_size(corner, side),
            all,
            ink,
        );
    }
}

/// Of a tab or a group.
fn tab_id(number: u64) -> Id {
    Id::unique(("tab", number))
}

/// The groups that have tabs, with the places of their signs.
type Heads = [(usize, Vec2)];

/// The middle of what is before a group, or after it: a tab, or another group with all its tabs.
fn neighbor(
    shown: &Shown,
    pinned: usize,
    slots: &[Vec2],
    heads: &Heads,
    group: u64,
    is_forward: bool,
) -> Option<f32> {
    let tabs = &shown.tabs[pinned..];
    let is_own = |tab: &Tab| tab.group == Some(group);
    let place = if is_forward {
        tabs.iter().rposition(is_own)? + 1
    } else {
        tabs.iter().position(is_own)?.checked_sub(1)?
    };
    let other = tabs.get(place)?.group;
    let Some(other) = other else {
        return Some(slots[place].x + slots[place].y / 2.0);
    };
    let (_, head) = (heads.iter()).find(|(head, _)| shown.groups[*head].number == other)?;
    let last = tabs.iter().rposition(|tab| tab.group == Some(other))?;
    Some((head.x + slots[last].x + slots[last].y) / 2.0)
}

/// What becomes of the tab at `place` when its middle is held there. `total` is where they end.
fn drop_at(
    shown: &Shown,
    pinned: usize,
    slots: &[Vec2],
    heads: &Heads,
    total: f32,
    place: usize,
    middle: f32,
) -> Option<Order> {
    let tab = &shown.tabs[place];
    let is_in = |slot: &Vec2| slot.x <= middle && middle < slot.x + slot.y;
    let is_folded = |number: u64| {
        let mut groups = shown.groups.iter();
        groups.any(|group| group.is_folded && group.number == number)
    };
    let moves = |to: usize| (to != place).then_some(Order::MoveTab(tab.number, to));
    if let Some(at) = slots.iter().position(is_in) {
        let over = shown.tabs[pinned + at].group;
        if over.is_some() && over != tab.group {
            return Some(Order::JoinGroup(tab.number, over));
        }
        if middle > total - 4.0 && tab.group.is_some() {
            return Some(Order::JoinGroup(tab.number, None));
        }
        return moves(pinned + at);
    }
    let Some((group, slot)) = heads.iter().find(|(_, slot)| is_in(slot)) else {
        // Behind them all.
        return if tab.group.is_some() {
            Some(Order::JoinGroup(tab.number, None))
        } else {
            moves(shown.tabs.len() - 1)
        };
    };
    let number = shown.groups[*group].number;
    let is_own = |tab: &Tab| tab.group == Some(number);
    let first = shown.tabs.iter().position(is_own)?;
    if tab.group == Some(number) && first != place {
        moves(first)
    } else if tab.group.is_some() {
        Some(Order::JoinGroup(tab.number, None))
    } else if is_folded(number) {
        let half = slot.x + slot.y / 2.0;
        if place < first && middle > half {
            moves(shown.tabs.iter().rposition(is_own)?)
        } else if place > first && middle < half {
            moves(first)
        } else {
            None
        }
    } else {
        None
    }
}

/// The name on the sign of a group.
fn group_name(ui: &Ui, group: &Group) -> Arc<Galley> {
    let name = look::readable(ui, &group.name).into_owned();
    (ui.painter()).layout_no_wrap(name, look::strong(12.5), Look::of(ui).page)
}

/// What the tabs of a folded group use, because nobody sees their own signs.
fn hidden_capture(group: &Group, shown: &Shown) -> Option<Capture> {
    let tabs = (shown.tabs.iter()).filter(|tab| group.is_folded && tab.group == Some(group.number));
    Capture::all(tabs.filter_map(|tab| tab.capture))
}

/// How much room the sign takes.
fn group_width(ui: &Ui, group: &Group, capture: Option<Capture>) -> f32 {
    let name = if group.name.is_empty() {
        28.0
    } else {
        group_name(ui, group).size().x.min(LONGEST_GROUP) + 24.0
    };
    name + capture.map_or(0.0, |_| CAPTURE_SIGN)
}

/// The room for what a folded group uses.
const CAPTURE_SIGN: f32 = 22.0;

/// Shows the sign of a group, and a line below its tabs up to `end`.
fn show_group(
    ui: &mut Ui,
    rect: Rect,
    end: f32,
    group: &Group,
    shown: &Shown,
    orders: &mut Vec<Order>,
) {
    let look = Look::of(ui);
    let color = group_color(ui, group.color);
    let capture = hidden_capture(group, shown);
    let whole = rect;
    let rect = rect.with_max_x(rect.right() - capture.map_or(0.0, |_| CAPTURE_SIGN));
    let response = ui.interact(
        whole.with_min_y(0.0),
        tab_id(group.number),
        Sense::click_and_drag(),
    );
    let middle = rect.center().y;
    if let Some(capture) = capture {
        let place = pos2(rect.right() + CAPTURE_SIGN / 2.0 - 3.0, middle);
        capture.sign(ui.painter(), place, look.danger);
    }
    if end > rect.right() + 1.0 {
        let line = Rect::from_min_max(
            pos2(rect.left() + 4.0, rect.bottom() - 2.0),
            pos2(end - 2.0, rect.bottom()),
        );
        ui.painter().rect_filled(line, 1, color);
    }
    let hovered = f32::from(u8::from(response.hovered()));
    let hovered = motion::follow(ui, response.id, hovered, motion::HOVER);
    let ground = color.lerp_to_gamma(look.text, 0.15 * hovered);
    let plate = Rect::from_x_y_ranges(rect.x_range().shrink(4.0), middle - 11.0..=middle + 11.0);
    if group.name.is_empty() {
        // Folded, it's a ring.
        let place = pos2(rect.center().x, middle);
        if group.is_folded {
            (ui.painter()).circle_stroke(place, 6.0, Stroke::new(3.0, ground));
        } else {
            ui.painter().circle_filled(place, 7.0, ground);
        }
    } else {
        let name = group_name(ui, group);
        let text = plate.shrink2(vec2(8.0, 0.0));
        let is_cut = name.size().x > text.width() + 0.5;
        let at = pos2(text.left(), middle - name.size().y / 2.0);
        ui.painter().rect_filled(plate, 7, ground);
        let painter = ui.painter().with_clip_rect(text.intersect(ui.clip_rect()));
        painter.galley(at, name, look.page);
        if is_cut {
            fade_out(&painter, text, ground);
        }
    }
    look::focus_ring(ui, plate.expand(2.0), &response, 9);
    let count = shown.tabs.iter();
    let count = count.filter(|tab| tab.group == Some(group.number)).count();
    let mut name = format!("Group {}: {count} tabs", group.name);
    if let Some(capture) = capture {
        name += &format!(", uses the {}", capture.name());
    }
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, !group.is_folded, &name));
    if response.clicked() {
        orders.push(Order::FoldGroup(group.number, !group.is_folded));
    }
    let has_key = response.has_focus()
        && ui.input(|input| input.modifiers.shift && input.key_pressed(Key::F10));
    if response.secondary_clicked() || has_key {
        orders.push(Order::ShowGroupMenu(group.number, rect.left() as i32));
    }
}

fn show_tab(
    ui: &mut Ui,
    rect: Rect,
    tab: &Tab,
    is_front: bool,
    icon: Option<&Drawn>,
    orders: &mut Vec<Order>,
) {
    let look = Look::of(ui);
    let id = tab_id(tab.number);
    // The mouse stops at the edge of a full screen.
    let response = ui.interact(rect.with_min_y(0.0), id, Sense::click_and_drag());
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
    let has_sound = tab.sound != Sound::None;
    // Without room for its own place, the sign is where the icon is, and only the menu mutes the tab.
    let is_small = tab.is_pinned || rect.width() < 90.0;
    let left = match icon {
        _ if (has_sound || tab.capture.is_some()) && is_small => {
            let place = if tab.is_pinned {
                rect.width() / 2.0
            } else {
                16.0
            };
            let place = pos2(rect.left() + place, middle);
            match tab.capture {
                Some(capture) => capture.sign(&painter, place, look.danger),
                None => speaker(&painter, place, look.text, tab.sound == Sound::Muted),
            }
            28.0
        }
        // It fades while the next page is on its way.
        Some(icon) => {
            let place = if tab.is_pinned {
                rect.width() / 2.0
            } else {
                18.0
            };
            icon.show(&painter, pos2(rect.left() + place, middle), 1.0 - 0.6 * up);
            32.0
        }
        None => {
            let ink = if is_front { look.accent } else { look.iron };
            let place = if tab.is_pinned {
                rect.width() / 2.0
            } else {
                15.0
            };
            let place = pos2(rect.left() + place, middle + 1.0);
            look::pin(&painter, place, 0.55 * up, ink);
            25.0
        }
    };

    let has_cross = !tab.is_pinned && (is_front || is_hovered || rect.width() > 110.0);
    let mut right = if has_cross { 30.0 } else { 8.0 };
    let speaker_at = rect.right() - right - 8.0;
    let has_speaker = has_sound && !is_small;
    if has_speaker {
        right += 22.0;
    }
    let capture_at = rect.right() - right - 8.0;
    let capture = tab.capture.filter(|_| !is_small);
    if capture.is_some() {
        right += 22.0;
    }
    let text = Rect::from_min_max(
        pos2(rect.left() + left, rect.top()),
        pos2(rect.right() - right, rect.bottom()),
    );
    let color = if is_front { look.text } else { look.muted };
    let name = if tab.is_pinned { "" } else { &tab.name };
    let name = look::readable(ui, name).into_owned();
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
    let has_key = response.has_focus()
        && ui.input(|input| input.modifiers.shift && input.key_pressed(Key::F10));
    let mut wants_menu = response.secondary_clicked() || has_key;
    let mut closes = response.middle_clicked();
    if has_cross && rect.width() > 40.0 {
        let place = pos2(rect.right() - 17.0, middle);
        let name = format!("Close tab: {}", tab.name);
        let cross = small_sign_button(ui, id.with("cross"), place, 20.0, &name, true, cross);
        closes |= cross.clicked();
        wants_menu |= cross.secondary_clicked();
    }
    if has_speaker {
        let is_muted = tab.sound == Sound::Muted;
        let what = if is_muted { "Unmute" } else { "Mute" };
        let name = format!("{what} tab: {}", tab.name);
        let place = pos2(speaker_at, middle);
        let sign = |painter: &Painter, center, ink| speaker(painter, center, ink, is_muted);
        let button = small_sign_button(ui, id.with("sound"), place, 20.0, &name, true, sign);
        if button.clicked() {
            orders.push(Order::MuteTab(tab.number, !is_muted));
        }
        closes |= button.middle_clicked();
        wants_menu |= button.secondary_clicked();
    }
    if let Some(capture) = capture {
        let name = format!("Turn off {}: {}", capture.name(), tab.name);
        let place = pos2(capture_at, middle);
        // In the color that it also has in a small tab, whether the mouse is there or not.
        let sign = |painter: &Painter, center, _| capture.sign(painter, center, look.danger);
        let button = small_sign_button(ui, id.with("capture"), place, 20.0, &name, true, sign);
        if button.clicked() {
            orders.push(Order::StopCaptures(tab.number));
        }
        closes |= button.middle_clicked();
        wants_menu |= button.secondary_clicked();
    }
    if wants_menu {
        orders.push(Order::ShowTabMenu(tab.number, rect.left() as i32));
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

/// A button that says in words what it does.
struct WordButton {
    name: &'static str,
    text: Arc<Galley>,
    size: Vec2,
}

impl WordButton {
    fn new(ui: &Ui, name: &'static str) -> Self {
        let (font, ink) = (look::strong(13.0), Look::of(ui).text);
        let text = ui.painter().layout_no_wrap(name.into(), font, ink);
        let size = vec2((text.size().x + 22.0).ceil(), 28.0);
        Self { name, text, size }
    }

    fn show(self, ui: &Ui, center: Pos2) -> Response {
        let look = Look::of(ui);
        let rect = Rect::from_center_size(center, self.size);
        let id = Id::unique(self.name);
        let response = ui.interact(rect, id, Sense::click());
        let hovered = f32::from(u8::from(response.hovered()));
        let hovered = motion::follow(ui, id, hovered, motion::HOVER);
        let ground = look.quiet.lerp_to_gamma(look.quiet_hovered, hovered);
        let edge = Stroke::new(1.0, look.line);
        let painter = ui.painter();
        painter.rect(rect, 7, ground, edge, StrokeKind::Inside);
        painter.galley(center - self.text.size() / 2.0, self.text, look.text);
        look::focus_ring(ui, rect.shrink(2.0), &response, 5);
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, self.name));
        response
    }
}

/// The button for the list of downloads. A line in it shows how far they are. Returns whether it was
/// clicked.
fn show_files_button(ui: &Ui, place: Pos2, arriving: Option<f32>) -> bool {
    let button = sign_button(ui, place, "Downloads", true, |painter, at, ink| {
        let lines: [&[_]; 2] = [
            &[(0.0, -6.5), (0.0, 2.0)],
            &[(-3.8, -1.8), (0.0, 2.0), (3.8, -1.8)],
        ];
        draw_lines(painter, at, ink, &lines);
    });
    let line = Rect::from_center_size(place + vec2(0.0, 6.5), vec2(14.0, 2.5));
    let look = Look::of(ui);
    if let Some(part) = arriving {
        let id = Id::unique("arriving files");
        let part = motion::follow(ui, id, part, motion::CHANGE);
        ui.painter().rect_filled(line, 1, look.iron);
        let done = line.with_max_x(line.left() + line.width() * part);
        ui.painter().rect_filled(done, 1, look.accent);
    } else {
        ui.painter().rect_filled(line, 1, look.muted);
    }
    button.clicked()
}

/// Draws a small picture around a place.
type Sign = fn(&Painter, Pos2, Color32);

/// Whether the page in front loads.
fn is_loading(shown: &Shown) -> bool {
    (shown.tabs.iter()).any(|tab| tab.number == shown.front && tab.is_loading)
}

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
    sign: impl FnOnce(&Painter, Pos2, Color32),
) -> Response {
    let look = Look::of(ui);
    let rect = Rect::from_center_size(center, Vec2::splat(size));
    let sense = if is_enabled {
        // A tab below it would take it for a drag, and come to the front.
        Sense::click_and_drag()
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

/// Its right end is at `right`. In a narrow window it's only a sign, because the address matters more.
fn update_button(ui: &Ui, right: Pos2, has_text: bool, keeps_tabs: bool) -> Response {
    let look = Look::of(ui);
    // Nobody should be surprised by that.
    let name = if keeps_tabs {
        "Restart to update"
    } else {
        "Update (closes all tabs)"
    };
    let (font, ink) = (FontId::proportional(13.0), Color32::WHITE);
    let galley = ui.painter().layout_no_wrap(name.into(), font, ink);
    let width = if has_text {
        galley.size().x + 22.0
    } else {
        BUTTON
    };
    let rect = Rect::from_center_size(right - vec2(width / 2.0, 0.0), vec2(width, BUTTON - 4.0));
    let response = ui.interact(rect, Id::unique("update"), Sense::click());
    let hovered = f32::from(u8::from(response.hovered()));
    let hovered = motion::follow(ui, response.id, hovered, motion::HOVER);
    let fill = look.accent.lerp_to_gamma(look.accent_hovered, hovered);
    ui.painter().rect_filled(rect, 7, fill);
    if has_text {
        let at = rect.center() - galley.size() / 2.0;
        ui.painter().galley(at, galley, ink);
    } else {
        // An arrow to a line.
        let lines: [&[_]; 3] = [
            &[(0.0, 3.0), (0.0, -6.0)],
            &[(-4.0, -2.0), (0.0, -6.0), (4.0, -2.0)],
            &[(-5.0, 6.0), (5.0, 6.0)],
        ];
        draw_lines(ui.painter(), rect.center(), ink, &lines);
    }
    look::focus_ring(ui, rect.shrink(2.0), &response, 5);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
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

/// With waves, or crossed out.
fn speaker(painter: &Painter, center: Pos2, ink: Color32, is_muted: bool) {
    let body = [
        (-6.0, -2.0),
        (-3.5, -2.0),
        (-0.5, -5.0),
        (-0.5, 5.0),
        (-3.5, 2.0),
        (-6.0, 2.0),
        (-6.0, -2.0),
    ];
    let sides: [&[_]; 2] = if is_muted {
        [&[(2.0, -2.2), (6.4, 2.2)], &[(2.0, 2.2), (6.4, -2.2)]]
    } else {
        [
            &[(2.0, -2.0), (2.8, 0.0), (2.0, 2.0)],
            &[(4.2, -4.4), (5.4, -2.4), (5.9, 0.0), (5.4, 2.4), (4.2, 4.4)],
        ]
    };
    draw_lines(painter, center, ink, &[&body, sides[0], sides[1]]);
}

fn microphone(painter: &Painter, center: Pos2, ink: Color32) {
    let head = Rect::from_center_size(center - vec2(0.0, 2.0), vec2(5.0, 9.0));
    painter.rect_filled(head, 2.5, ink);
    let holder = [
        (-5.0, -1.5),
        (-4.3, 1.8),
        (-2.5, 3.7),
        (0.0, 4.4),
        (2.5, 3.7),
        (4.3, 1.8),
        (5.0, -1.5),
    ];
    draw_lines(painter, center, ink, &[&holder, &[(0.0, 4.4), (0.0, 7.0)]]);
}

fn camera(painter: &Painter, center: Pos2, ink: Color32) {
    let body = Rect::from_center_size(center - vec2(2.0, 0.0), vec2(10.0, 9.0));
    painter.rect_filled(body, 2.0, ink);
    let lens = [(4.0, 0.0), (7.0, -3.5), (7.0, 3.5)];
    let lens = lens.map(|(x, y)| center + vec2(x, y));
    painter.add(egui::Shape::convex_polygon(lens.into(), ink, Stroke::NONE));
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

fn double_arrow(painter: &Painter, center: Pos2, ink: Color32) {
    let lines: [&[_]; 2] = [
        &[(-5.0, -4.0), (-1.0, 0.0), (-5.0, 4.0)],
        &[(1.0, -4.0), (5.0, 0.0), (1.0, 4.0)],
    ];
    draw_lines(painter, center, ink, &lines);
}

fn folder(painter: &Painter, center: Pos2, ink: Color32) {
    let line = [
        (-6.0, 4.5),
        (-6.0, -4.5),
        (-1.5, -4.5),
        (0.0, -2.5),
        (6.0, -2.5),
        (6.0, 4.5),
        (-6.0, 4.5),
        (-6.0, 3.8),
    ];
    draw_lines(painter, center, ink, &[&line]);
}

fn star(painter: &Painter, center: Pos2, ink: Color32, is_full: bool) {
    let points: Vec<_> = (0..=10_u8)
        .map(|step| {
            let angle = (36.0 * f32::from(step) - 90.0).to_radians();
            let away = if step % 2 == 0 { 7.2 } else { 3.2 };
            center + away * vec2(angle.cos(), angle.sin()) + vec2(0.0, 0.5)
        })
        .collect();
    if is_full {
        // It isn't convex, so it's made of a triangle from the middle to each side.
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(center + vec2(0.0, 0.5), ink);
        for point in &points {
            mesh.colored_vertex(*point, ink);
        }
        for corner in 1..=10 {
            mesh.add_triangle(0, corner, corner + 1);
        }
        painter.add(mesh);
    }
    painter.line(points, Stroke::new(1.4, ink));
}

fn clock(painter: &Painter, center: Pos2, ink: Color32) {
    painter.circle_stroke(center, 6.5, Stroke::new(1.5, ink));
    draw_lines(
        painter,
        center,
        ink,
        &[&[(0.0, -3.8), (0.0, 0.4), (2.8, 1.8)]],
    );
}

fn up(painter: &Painter, center: Pos2, ink: Color32) {
    draw_lines(
        painter,
        center,
        ink,
        &[&[(-5.0, 2.6), (0.0, -2.6), (5.0, 2.6)]],
    );
}

fn down(painter: &Painter, center: Pos2, ink: Color32) {
    draw_lines(
        painter,
        center,
        ink,
        &[&[(-5.0, -2.6), (0.0, 2.6), (5.0, -2.6)]],
    );
}

/// Most of a circle, with a corner where it begins.
fn stop(painter: &Painter, center: Pos2, ink: Color32) {
    let lines: [&[_]; 2] = [&[(-5.0, -5.0), (5.0, 5.0)], &[(-5.0, 5.0), (5.0, -5.0)]];
    draw_lines(painter, center, ink, &lines);
}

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

/// It's struck through while nothing is blocked.
fn draw_shield(painter: &Painter, center: Pos2, ink: Color32, is_on: bool) {
    let edge = [
        (0.0, -7.0),
        (5.5, -5.0),
        (5.5, 0.0),
        (4.2, 3.4),
        (0.0, 7.0),
        (-4.2, 3.4),
        (-5.5, 0.0),
        (-5.5, -5.0),
        (0.0, -7.0),
        (0.6, -6.8),
    ];
    let within: &[_] = if is_on {
        &[(-2.4, -0.2), (-0.5, 1.8), (2.6, -2.2)]
    } else {
        &[(-6.5, 6.5), (6.5, -6.5)]
    };
    draw_lines(painter, center, ink, &[&edge, within]);
}

/// A field with a password in it.
fn form(painter: &Painter, center: Pos2, ink: Color32) {
    let field = Rect::from_center_size(center, vec2(17.0, 11.0));
    painter.rect_stroke(field, 2, Stroke::new(1.5, ink), StrokeKind::Middle);
    for x in [-4.0, 0.0, 4.0] {
        painter.circle_filled(center + vec2(x, 0.0), 1.2, ink);
    }
}

/// Something that is put away.
fn tray(painter: &Painter, center: Pos2, ink: Color32) {
    let lines: [&[_]; 3] = [
        &[(0.0, -6.5), (0.0, 2.0)],
        &[(-3.5, -1.5), (0.0, 2.0), (3.5, -1.5)],
        &[(-6.5, 2.0), (-6.5, 6.0), (6.5, 6.0), (6.5, 2.0)],
    ];
    draw_lines(painter, center, ink, &lines);
}

/// For a page that anybody on the way can read. The shackle has come out on one side.
fn open_lock(painter: &Painter, center: Pos2, ink: Color32) {
    let body = Rect::from_center_size(center + vec2(-1.0, 2.5), vec2(9.0, 7.0));
    painter.rect_filled(body, 1.3, ink);
    let shackle = [
        (0.6, -1.0),
        (0.6, -4.0),
        (1.4, -5.6),
        (3.2, -6.3),
        (5.0, -5.6),
        (5.8, -4.0),
        (5.8, -2.0),
    ];
    draw_lines(painter, center, ink, &[&shackle]);
}

/// The new ways to exchange keys hide them in a lattice, so this lock is one of its cells.
fn lattice_lock(painter: &Painter, center: Pos2, ink: Color32) {
    let middle = center + vec2(0.0, 2.2);
    let corners = [
        (4.4, 0.0),
        (2.2, 3.8),
        (-2.2, 3.8),
        (-4.4, 0.0),
        (-2.2, -3.8),
        (2.2, -3.8),
    ];
    let corners = corners.map(|(x, y)| middle + vec2(x, y)).to_vec();
    painter.add(Shape::closed_line(corners, Stroke::new(3.4, ink)));
    let shackle = [
        (-2.7, -3.0),
        (-2.7, -5.2),
        (-1.8, -6.9),
        (0.0, -7.6),
        (1.8, -6.9),
        (2.7, -5.2),
        (2.7, -3.0),
    ];
    draw_lines(painter, center, ink, &[&shackle]);
}

/// Dark blue, or as close to it as can be seen on a dark ground.
fn post_quantum(is_dark: bool) -> Color32 {
    if is_dark {
        Color32::from_rgb(0x8c, 0xae, 0xf5)
    } else {
        Color32::from_rgb(0x1f, 0x3b, 0x82)
    }
}
