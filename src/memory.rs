//! What the browser remembers from one start to the next: the history, the bookmarks,
//! the tabs and the settings.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::keep::{Found, Keeper, Name};
use crate::places::{self, Places, now};
use crate::settings::Settings;

/// The longest time that something new isn't on the disk yet.
const PAUSE: Duration = Duration::from_secs(5);
/// How many closed tabs can come back.
const MOST_CLOSED: usize = 50;

/// The tabs of a window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub addresses: Vec<String>,
    /// The place of the one in front.
    pub front: usize,
    /// The browser only starts again, so they come back without being asked for.
    pub goes_on: bool,
}

/// Whether anything outlives this run of the browser.
enum Disk {
    /// The system hasn't given the key yet.
    Waits,
    Works,
    Fails(String),
}

pub struct Memory {
    pub history: Places,
    pub bookmarks: Places,
    pub settings: Settings,
    kept_settings: Settings,
    keeper: Keeper,
    disk: Disk,
    /// What was on the disk, once it's read.
    found: Arc<Mutex<Option<Result<Found, String>>>>,
    /// What was closed, one tab or a whole window at a time. The last one comes back first.
    closed: Vec<Session>,
    /// The tabs as they are now, and as they are on the disk.
    tabs: Session,
    kept_tabs: Session,
    has_news: bool,
    /// The person has forgotten something before the disk was read, so its tabs are gone too.
    has_forgotten: bool,
    next: Instant,
}

impl Memory {
    /// Calls `wake` when there is something for `load`.
    pub fn new(wake: impl FnOnce() + Send + 'static) -> Self {
        let found = Arc::<Mutex<_>>::default();
        let place = found.clone();
        let keeper = Keeper::start(move |found| {
            *place.lock().unwrap_or_else(PoisonError::into_inner) = Some(found);
            wake();
        });
        Self {
            history: Places::new(Name::History),
            bookmarks: Places::new(Name::Bookmarks),
            settings: Settings::default(),
            kept_settings: Settings::default(),
            keeper,
            disk: Disk::Waits,
            found,
            closed: Vec::new(),
            tabs: Session::default(),
            kept_tabs: Session::default(),
            has_news: false,
            has_forgotten: false,
            next: Instant::now(),
        }
    }

    /// Takes in what was on the disk, once it's there. Returns the tabs that have to come back now, if
    /// there are any.
    pub fn load(&mut self) -> Option<Option<Session>> {
        let found = self
            .found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let [history, bookmarks, tabs, settings] = match found {
            Ok(found) => found,
            Err(reason) => {
                self.disk = Disk::Fails(reason);
                return None;
            }
        };
        self.disk = Disk::Works;
        if let Some(settings) = settings.last() {
            self.kept_settings = Settings::read(settings);
        }
        self.settings.come_after(&self.kept_settings);
        if !self.settings.keeps_history {
            // Only now it's known that these pages shouldn't be kept.
            self.history.forget_unwritten();
        }
        self.history.load(&history, now());
        self.bookmarks.load(&bookmarks, now());
        self.has_news = true;
        if self.has_forgotten {
            self.write_tabs();
            return Some(None);
        }
        let last = tabs.last().and_then(|it| postcard::from_bytes(it).ok());
        self.kept_tabs = last.clone().unwrap_or_default();
        let comes_back = |last: &Session| last.goes_on || self.settings.brings_tabs_back;
        if last.as_ref().is_some_and(comes_back) {
            return Some(last);
        }
        // Whatever was closed since the start comes back first.
        self.closed.splice(0..0, last);
        Some(None)
    }

    /// Why nothing is kept, if that's so.
    pub fn problem(&self) -> Option<&str> {
        match &self.disk {
            Disk::Fails(reason) => Some(reason),
            _ => None,
        }
    }

    /// Whether what is here outlives the browser.
    pub fn works(&self) -> bool {
        matches!(self.disk, Disk::Works)
    }

    /// The person was on another page, or has marked one.
    pub fn has_changed(&mut self) {
        self.has_news = true;
    }

    pub fn set_tabs(&mut self, tabs: Session) {
        if self.tabs != tabs {
            self.tabs = tabs;
            self.has_news = true;
        }
    }

    pub fn close(&mut self, address: Option<&Url>) {
        let Some(address) = address.and_then(places::to_keep) else {
            return;
        };
        if self.closed.len() == MOST_CLOSED {
            self.closed.remove(0);
        }
        self.closed.push(Session {
            addresses: vec![address],
            ..Session::default()
        });
    }

    pub fn reopen(&mut self) -> Option<Session> {
        self.closed.pop()
    }

    pub fn can_reopen(&self) -> bool {
        !self.closed.is_empty()
    }

    /// Forgets where the person was since then, and all tabs that aren't open any more.
    pub fn forget_since(&mut self, time: u64) {
        if time == 0 {
            // Before anything new is written.
            self.keeper.forget();
        }
        self.history.forget_since(time);
        self.closed.clear();
        self.kept_tabs = self.tabs.clone();
        if self.works() {
            self.write_tabs();
        } else {
            self.has_forgotten = true;
        }
        self.has_news = true;
    }

    /// Writes what is new, if it's time for that. Returns when it's time next.
    pub fn follow(&mut self) -> Option<Instant> {
        if !self.has_news || !self.works() {
            return None;
        }
        if Instant::now() < self.next {
            return Some(self.next);
        }
        self.write();
        None
    }

    fn write(&mut self) {
        self.history.write(&self.keeper, now());
        self.bookmarks.write(&self.keeper, now());
        if self.settings != self.kept_settings {
            self.kept_settings = self.settings.clone();
            self.keeper.replace(Name::Settings, self.settings.write());
        }
        // Without any page there is nothing to come back to, and the last ones still can.
        if self.tabs != self.kept_tabs && !self.tabs.addresses.is_empty() {
            self.kept_tabs = self.tabs.clone();
            self.write_tabs();
        }
        self.has_news = false;
        self.next = Instant::now() + PAUSE;
    }

    fn write_tabs(&self) {
        let tabs = postcard::to_allocvec(&self.kept_tabs).expect("this can always be written");
        self.keeper.replace(Name::Tabs, tabs);
    }

    /// The browser ends. If it only starts again, the tabs come back then.
    pub fn finish(&mut self, goes_on: bool) {
        if self.works() {
            self.tabs.goes_on = goes_on;
            self.write();
        }
        if self.works() || self.has_forgotten {
            self.keeper.finish();
        }
    }
}
