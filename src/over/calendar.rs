//! The calendar and the clock for a field in a page. What the person chooses is written as HTML does:
//! <https://html.spec.whatwg.org/multipage/#dates-and-times>

use egui::{
    Color32, FontId, Key, Layout, Rect, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2, vec2,
};
use jiff::civil::{Date, DateTime, ISOWeekDate, Time, Weekday};
use jiff::{Span, ToSpan, ZonedDateTime};
use servo_constellation_traits::{DateKind, DateRequest};

use super::view::Answer;
use crate::bar::look::{self, Kind, Look};

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// So many years are shown together.
const YEARS: i16 = 12;

/// What the person looks at.
#[derive(Clone, Copy, PartialEq)]
enum Level {
    Days,
    Months,
    Years,
    /// There is only a time.
    Clock,
}

pub struct Calendar {
    kind: DateKind,
    level: Level,
    /// A day in the month that is shown.
    shown: Date,
    chosen: Option<DateTime>,
    now: DateTime,
    least: Option<DateTime>,
    most: Option<DateTime>,
    /// As the person writes it.
    text: String,
    /// What it belongs to, in points of the window.
    pub beside: Rect,
}

struct Cell {
    text: String,
    is_chosen: bool,
    is_enabled: bool,
    /// Today, for example.
    is_now: bool,
}

/// Only the time of these counts.
const SOME_DAY: Date = Date::constant(2000, 1, 1);

fn read(kind: DateKind, text: &str) -> Option<DateTime> {
    let text = text.trim();
    let start = |date: Date| date.to_datetime(Time::midnight());
    match kind {
        DateKind::Date => text.parse().ok().map(start),
        DateKind::DatetimeLocal => text.parse().ok(),
        DateKind::Month => format!("{text}-01").parse().ok().map(start),
        DateKind::Time => text.parse().ok().map(|time| SOME_DAY.to_datetime(time)),
        DateKind::Week => {
            let day = format!("{text}-1").parse::<ISOWeekDate>().ok()?;
            Some(start(day.date()))
        }
    }
    .filter(|at| at.year() > 0)
}

fn write(kind: DateKind, at: DateTime) -> String {
    let (year, month, day) = (at.year(), at.month(), at.day());
    let mut time = format!("{:02}:{:02}", at.hour(), at.minute());
    if at.second() != 0 {
        time += &format!(":{:02}", at.second());
    }
    match kind {
        DateKind::Date => format!("{year:04}-{month:02}-{day:02}"),
        DateKind::DatetimeLocal => format!("{year:04}-{month:02}-{day:02}T{time}"),
        DateKind::Month => format!("{year:04}-{month:02}"),
        DateKind::Time => time,
        DateKind::Week => {
            let week = at.date().iso_week_date();
            format!("{:04}-W{:02}", week.year(), week.week())
        }
    }
}

impl Calendar {
    pub fn new(request: &DateRequest, beside: Rect) -> Self {
        Self::at(request, beside, ZonedDateTime::now().datetime())
    }

    pub(super) fn at(request: &DateRequest, beside: Rect, now: DateTime) -> Self {
        let kind = request.kind;
        let limit = |text: &str| read(kind, text);
        let (mut least, mut most) = (limit(&request.least), limit(&request.most));
        // For times, that means over midnight.
        if least > most && most.is_some() {
            (least, most) = (None, None);
        }
        let chosen = read(kind, &request.now);
        let near = chosen.unwrap_or(now);
        let near = least.map_or(near, |least| near.max(least));
        let near = most.map_or(near, |most| near.min(most));
        Self {
            kind,
            level: Self::lowest(kind),
            shown: near.date(),
            chosen,
            now,
            least,
            most,
            text: chosen.map_or_else(String::new, |at| write(kind, at)),
            beside,
        }
    }

    /// Where the person can choose.
    fn lowest(kind: DateKind) -> Level {
        match kind {
            DateKind::Month => Level::Months,
            DateKind::Time => Level::Clock,
            _ => Level::Days,
        }
    }

    /// What the field gets. Nothing if what the person has written is no date.
    pub fn chosen(&self) -> Option<String> {
        if self.text.trim().is_empty() {
            return Some(String::new());
        }
        self.chosen.map(|at| write(self.kind, at))
    }

    pub fn size(&self) -> Vec2 {
        let height = match self.kind {
            DateKind::Time => 266.0,
            DateKind::DatetimeLocal => 492.0,
            _ => 382.0,
        };
        vec2(300.0, height)
    }

    fn choose(&mut self, at: DateTime) {
        self.chosen = Some(at);
        self.shown = at.date();
        self.text = write(self.kind, at);
    }

    /// Whether some of the time from `start` up to `end` can be chosen.
    fn is_allowed(&self, start: Date, end: Date) -> bool {
        self.least.is_none_or(|least| end >= least.date())
            && self.most.is_none_or(|most| start <= most.date())
    }

    fn go(&mut self, by: Span) {
        self.shown = self.shown.checked_add(by).unwrap_or(self.shown);
    }

    pub fn show(&mut self, ui: &mut Ui, ready: f32) -> Option<Answer> {
        let is_picked = match self.level {
            Level::Clock => false,
            Level::Days => self.show_days(ui),
            Level::Months => self.show_months(ui),
            Level::Years => self.show_years(ui),
        };
        let mut answer = is_picked.then_some(Answer::Yes);
        if self.kind == DateKind::Time
            || self.kind == DateKind::DatetimeLocal && self.level == Level::Days
        {
            self.show_clock(ui);
        }
        ui.add_space(8.0);
        let example = write(self.kind, self.now);
        let edit = TextEdit::singleline(&mut self.text).hint_text(&example);
        let written = look::edit_field(ui, "In writing", edit, 14);
        if written.changed() {
            self.chosen = read(self.kind, &self.text);
            self.shown = self.chosen.map_or(self.shown, |at| at.date());
        }
        ui.add_space(4.0);
        ui.with_layout(Layout::right_to_left(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if look::button(ui, Kind::Main, "Use").clicked() {
                answer = Some(Answer::Yes);
            }
            if look::button(ui, Kind::Quiet, "Clear").clicked() {
                self.text.clear();
                answer = Some(Answer::Yes);
            }
        });
        if !written.has_focus() {
            self.hear_arrows(ui);
        }
        ui.input(|input| {
            if input.key_pressed(Key::Escape) {
                answer = Some(Answer::No);
            } else if input.key_pressed(Key::Enter) && answer.is_none() {
                answer = Some(Answer::Yes);
            }
        });
        // It stays open while there is something else than a date.
        let is_useless = answer == Some(Answer::Yes) && self.chosen().is_none();
        if is_useless {
            written.request_focus();
        }
        answer.filter(|_| ready >= 1.0 && !is_useless)
    }

    fn hear_arrows(&mut self, ui: &Ui) {
        let [x, y]: [Span; 2] = match self.kind {
            DateKind::Date | DateKind::DatetimeLocal => [1.day(), 7.days()],
            DateKind::Week => [7.days(), 7.days()],
            DateKind::Month => [1.month(), 3.months()],
            DateKind::Time => [1.minute(), 1.hour()],
        };
        let keys = [
            (Key::ArrowLeft, -x),
            (Key::ArrowRight, x),
            (Key::ArrowUp, -y),
            (Key::ArrowDown, y),
        ];
        for (key, by) in keys {
            if !ui.input(|input| input.key_pressed(key)) {
                continue;
            }
            // The first key only shows where they start.
            let at = match self.chosen {
                Some(at) => at.checked_add(by).ok(),
                None => Some(self.default()),
            };
            let at = at.map(|at| match self.kind {
                DateKind::Time => SOME_DAY.to_datetime(at.time()),
                _ => at,
            });
            if let Some(at) = at.filter(|at| at.year() > 0 && self.is_allowed(at.date(), at.date()))
            {
                self.level = Self::lowest(self.kind);
                self.choose(at);
            }
        }
    }

    /// The day that is shown, now, in whole minutes.
    fn default(&self) -> DateTime {
        let time = self.now.time();
        let time = Time::new(time.hour(), time.minute(), 0, 0).unwrap_or_default();
        self.shown.to_datetime(time)
    }

    /// What is shown, with an arrow at each side. A click in the middle shows more at once.
    fn show_head(&mut self, ui: &mut Ui, text: &str, by: Span, above: Option<Level>) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
        let look = Look::of(ui);
        let button = |name: &str, place: Rect| {
            let response = ui.interact(place, ui.scope_id().with(name), Sense::click());
            if response.hovered() {
                ui.painter().rect_filled(place, 6, look.quiet_hovered);
            }
            response.clicked()
        };
        let side = Vec2::splat(32.0);
        let left = Rect::from_min_size(rect.min, side);
        let right = Rect::from_min_size(rect.right_top() - vec2(32.0, 0.0), side);
        let middle = rect.shrink2(vec2(40.0, 0.0));
        let is_left = button("before", left);
        let is_right = button("after", right);
        let is_middle = above.is_some() && button("more", middle);
        let painter = ui.painter();
        for (place, turn) in [(left, 1.0), (right, -1.0)] {
            let at = place.center();
            let points = [(2.5, -5.0), (-2.5, 0.0), (2.5, 5.0)]
                .map(|(x, y)| at + vec2(x * turn, y))
                .to_vec();
            painter.line(points, Stroke::new(1.6, look.text));
        }
        let font = FontId::proportional(15.0);
        painter.text(
            middle.center(),
            egui::Align2::CENTER_CENTER,
            text,
            font,
            look.text,
        );
        if is_left {
            self.go(-by);
        } else if is_right {
            self.go(by);
        } else if is_middle && let Some(above) = above {
            self.level = above;
        }
        ui.add_space(4.0);
    }

    fn show_days(&mut self, ui: &mut Ui) -> bool {
        let month = MONTHS[usize::from(self.shown.month().unsigned_abs()) - 1];
        let head = format!("{month} {}", self.shown.year());
        self.show_head(ui, &head, 1.month(), Some(Level::Months));
        let days = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
        let names = days.map(|name| Cell {
            text: name.into(),
            is_chosen: false,
            is_enabled: false,
            is_now: false,
        });
        show_cells(ui, "names", 7, 22.0, &names);
        let first = self.shown.first_of_month();
        let before = first.weekday().since(Weekday::Monday);
        let is_same = |one: Date, other: Date| match self.kind {
            DateKind::Week => {
                one.iso_week_date().week() == other.iso_week_date().week()
                    && one.iso_week_date().year() == other.iso_week_date().year()
            }
            _ => one == other,
        };
        // With the clock, it still fits into a small window.
        let height = if self.kind == DateKind::DatetimeLocal {
            24.0
        } else {
            28.0
        };
        // Always six weeks, so that nothing jumps.
        let dates: Vec<_> = (0..42)
            .map(|place| first.checked_add((place - i64::from(before)).days()).ok())
            .collect();
        let cells: Vec<_> = dates
            .iter()
            .map(|date| {
                let is_in_month = date.is_some_and(|date| date.month() == first.month());
                // The days of a week can be in two months.
                let is_shown = is_in_month || self.kind == DateKind::Week;
                let date = date.filter(|date| is_shown && date.year() > 0);
                Cell {
                    text: date.map_or_else(String::new, |date| date.day().to_string()),
                    is_chosen: date
                        .zip(self.chosen)
                        .is_some_and(|(date, chosen)| is_same(date, chosen.date())),
                    is_enabled: date.is_some_and(|date| match self.kind {
                        DateKind::Week => {
                            let monday = monday(date);
                            self.is_allowed(monday, monday)
                        }
                        _ => self.is_allowed(date, date),
                    }),
                    is_now: date == Some(self.now.date()),
                }
            })
            .collect();
        let picked = show_cells(ui, "days", 7, height, &cells);
        let Some(date) = picked.and_then(|place| dates[place]) else {
            return false;
        };
        let time = self.chosen.unwrap_or_else(|| self.default()).time();
        self.choose(match self.kind {
            DateKind::DatetimeLocal => date.to_datetime(time),
            _ => date.to_datetime(Time::midnight()),
        });
        // A time belongs to it too.
        self.kind != DateKind::DatetimeLocal
    }

    fn show_months(&mut self, ui: &mut Ui) -> bool {
        let head = self.shown.year().to_string();
        self.show_head(ui, &head, 1.year(), Some(Level::Years));
        let year = self.shown.year();
        let firsts: Vec<_> = (1..=12)
            .filter_map(|month| Date::new(year, month, 1).ok())
            .collect();
        let is_same = |first: Date, other: Date| first == other.first_of_month();
        let cells: Vec<_> = firsts
            .iter()
            .zip(MONTHS)
            .map(|(first, name)| Cell {
                text: name[..3].into(),
                is_chosen: (self.chosen).is_some_and(|chosen| is_same(*first, chosen.date())),
                is_enabled: self.is_allowed(*first, first.last_of_month()),
                is_now: is_same(*first, self.now.date()),
            })
            .collect();
        let Some(place) = show_cells(ui, "months", 3, 49.5, &cells) else {
            return false;
        };
        self.shown = firsts[place];
        if self.kind == DateKind::Month {
            self.choose(self.shown.to_datetime(Time::midnight()));
            return true;
        }
        self.level = Level::Days;
        false
    }

    fn show_years(&mut self, ui: &mut Ui) -> bool {
        let start = self.shown.year() - self.shown.year().rem_euclid(YEARS);
        let years = start..start + YEARS;
        let head = format!("{} to {}", start.max(1), start + YEARS - 1);
        self.show_head(ui, &head, i64::from(YEARS).years(), None);
        let cells: Vec<_> = years
            .map(|year| {
                let ends = Date::new(year, 1, 1).ok().zip(Date::new(year, 12, 31).ok());
                let ends = ends.filter(|_| year > 0);
                Cell {
                    text: ends.map_or_else(String::new, |_| year.to_string()),
                    is_chosen: self.chosen.is_some_and(|chosen| chosen.year() == year),
                    is_enabled: ends.is_some_and(|(start, end)| self.is_allowed(start, end)),
                    is_now: self.now.year() == year,
                }
            })
            .collect();
        if let Some(place) = show_cells(ui, "years", 3, 49.5, &cells) {
            let year = start + i16::try_from(place).unwrap_or(0);
            self.shown = Date::new(year, self.shown.month(), 1).unwrap_or(self.shown);
            self.level = Level::Months;
        }
        false
    }

    /// The hours of a day, and every fifth minute. The others can be written.
    fn show_clock(&mut self, ui: &mut Ui) {
        let chosen = self.chosen;
        let cell = |number: i8, of: fn(DateTime) -> i8| Cell {
            text: format!("{number:02}"),
            is_chosen: chosen.is_some_and(|at| of(at) == number),
            is_enabled: true,
            is_now: false,
        };
        let pick = |calendar: &mut Self, hour: Option<i8>, minute: Option<i8>| {
            let at = calendar.chosen.unwrap_or_else(|| calendar.default());
            // A new hour starts with its first minute.
            let is_new = calendar.chosen.is_none();
            let hour = hour.unwrap_or(at.hour());
            let minute = minute.unwrap_or(if is_new { 0 } else { at.minute() });
            if let Ok(time) = Time::new(hour, minute, 0, 0) {
                let day = match calendar.kind {
                    DateKind::Time => SOME_DAY,
                    _ => at.date(),
                };
                calendar.choose(day.to_datetime(time));
            }
        };
        look::label(ui, "Hour");
        let hours: Vec<_> = (0..24).map(|hour| cell(hour, DateTime::hour)).collect();
        if let Some(hour) = show_cells(ui, "hours", 12, 22.0, &hours) {
            pick(self, i8::try_from(hour).ok(), None);
        }
        look::label(ui, "Minute");
        let minutes: Vec<_> = (0..12)
            .map(|part| cell(part * 5, DateTime::minute))
            .collect();
        if let Some(part) = show_cells(ui, "minutes", 12, 22.0, &minutes) {
            pick(self, None, i8::try_from(part * 5).ok());
        }
    }
}

fn monday(date: Date) -> Date {
    let days = i64::from(date.weekday().since(Weekday::Monday));
    date.checked_sub(days.days()).unwrap_or(date)
}

/// Returns the one that the person has clicked on.
fn show_cells(
    ui: &mut Ui,
    name: &str,
    columns: usize,
    height: f32,
    cells: &[Cell],
) -> Option<usize> {
    let look = Look::of(ui);
    let rows = cells.len().div_ceil(columns);
    let width = ui.available_width() / columns as f32;
    let size = vec2(ui.available_width(), rows as f32 * height);
    let (place, _) = ui.allocate_exact_size(size, Sense::hover());
    let mut picked = None;
    for (number, cell) in cells.iter().enumerate() {
        let at = vec2(
            (number % columns) as f32 * width,
            (number / columns) as f32 * height,
        );
        let rect = Rect::from_min_size(place.min + at, vec2(width, height)).shrink(1.0);
        let mut ink = if cell.is_enabled {
            look.text
        } else {
            look.muted
        };
        if cell.is_enabled {
            let response = ui.interact(rect, ui.scope_id().with((name, number)), Sense::click());
            if response.clicked() {
                picked = Some(number);
            }
            if cell.is_chosen {
                ui.painter().rect_filled(rect, 6, look.accent);
                ink = Color32::WHITE;
            } else if response.hovered() {
                ui.painter().rect_filled(rect, 6, look.quiet_hovered);
            }
        }
        if cell.is_now {
            let edge = Stroke::new(1.0, look.accent_text);
            (ui.painter()).rect_stroke(rect, 6, edge, StrokeKind::Inside);
        }
        let font = FontId::proportional(13.0);
        (ui.painter()).text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            &cell.text,
            font,
            ink,
        );
    }
    picked
}
