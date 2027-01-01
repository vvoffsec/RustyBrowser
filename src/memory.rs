//! What the browser remembers from one start to the next: the history, the bookmarks,
//! the tabs and the settings.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::folders::Folders;
use crate::keep::{Found, Keeper, Name};
use crate::places::{self, Place, Places, now};
use crate::settings::{Search, Settings};

/// The longest time that something new isn't on the disk yet.
const PAUSE: Duration = Duration::from_secs(5);
/// After an error, such as a full disk.
const LONG_PAUSE: Duration = Duration::from_secs(30);
/// How many closed tabs can come back.
const MOST_CLOSED: usize = 50;

/// What has been closed.
pub enum Closed {
    Tab(Session),
    /// The one that the person used last comes first.
    Windows(Vec<Session>),
}

/// The tabs of a window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub addresses: Vec<String>,
    /// The place of the one in front.
    pub front: usize,
    /// The browser only starts again, so they come back without being asked for.
    pub goes_on: bool,
    /// How many of the first ones are pinned.
    pub pinned: usize,
    /// They're written after all windows, because older versions don't know them.
    #[serde(skip)]
    pub groups: Vec<Grouped>,
}

/// Tabs that stand side by side as a group.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Grouped {
    pub name: String,
    pub color: usize,
    pub is_folded: bool,
    /// The place of the first one, and how many there are.
    pub first: usize,
    pub count: usize,
}

/// Whether anything outlives this run of the browser.
enum Disk {
    /// The system hasn't given the key yet.
    Waits,
    Works,
    Fails(String),
    /// The window is private, so nothing should.
    Private,
}

type Tell = Box<dyn FnOnce(Result<Found, String>) + Send>;
type Report = Box<dyn Fn(Name, bool) + Send>;

fn locked<T>(it: &Mutex<T>) -> MutexGuard<'_, T> {
    it.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Memory {
    pub history: Places,
    pub bookmarks: Places,
    pub folders: Folders,
    pub settings: Settings,
    /// Those on the disk. None if they're lost, and then these wait for the person to say whether
    /// there is a history, because they may have turned it off.
    kept_settings: Option<Settings>,
    /// What the person has changed before the disk was read, each time from the first to the second.
    changes: Vec<[Settings; 2]>,
    has_lost_settings: bool,
    keeper: Keeper,
    disk: Disk,
    /// What was on the disk, once it's read.
    found: Arc<Mutex<Option<Result<Found, String>>>>,
    /// What the keeper has said about files since the last look.
    reports: Arc<Mutex<Vec<(Name, bool)>>>,
    /// The files that lack something, because they couldn't be written or deleted.
    lacking: BTreeSet<Name>,
    /// The last one comes back first.
    closed: Vec<Closed>,
    /// The tabs of each window as they are now, and as they are on the disk. The window that the
    /// person used last comes first.
    tabs: Vec<Session>,
    kept_tabs: Vec<Session>,
    has_news: bool,
    /// The person has forgotten something before the disk was read, so its tabs are gone too.
    has_forgotten: bool,
    next: Instant,
}

impl Memory {
    /// Calls `wake` when there is something for `load` or `look`.
    pub fn new(wake: impl Fn() + Clone + Send + 'static) -> Self {
        Self::with(Keeper::start, wake)
    }

    /// What a private window remembers until it closes.
    pub fn private(mut settings: Settings) -> Self {
        // A website could know the person by these.
        settings.allowed.clear();
        settings.refused.clear();
        settings.zooms.clear();
        settings.own_words.clear();
        Self {
            settings,
            disk: Disk::Private,
            ..Self::with(|_, _| Keeper::nobody(), || {})
        }
    }

    fn with(
        start: impl FnOnce(Tell, Report) -> Keeper,
        wake: impl Fn() + Clone + Send + 'static,
    ) -> Self {
        let found = Arc::<Mutex<_>>::default();
        let reports = Arc::<Mutex<Vec<_>>>::default();
        let (place, news) = (found.clone(), reports.clone());
        let wake_too = wake.clone();
        let tell = Box::new(move |found| {
            *locked(&place) = Some(found);
            wake();
        });
        let report = Box::new(move |name, is_right| {
            locked(&news).push((name, is_right));
            wake_too();
        });
        let keeper = start(tell, report);
        Self {
            history: Places::new(Name::History),
            bookmarks: Places::new(Name::Bookmarks),
            folders: Folders::default(),
            settings: Settings::default(),
            kept_settings: Some(Settings::default()),
            changes: Vec::new(),
            has_lost_settings: false,
            keeper,
            disk: Disk::Waits,
            found,
            reports,
            lacking: BTreeSet::new(),
            closed: Vec::new(),
            tabs: Vec::new(),
            kept_tabs: Vec::new(),
            has_news: false,
            has_forgotten: false,
            next: Instant::now(),
        }
    }

    /// Takes in what was on the disk, once it's there. Returns the tabs that have to come back now, if
    /// there are any.
    pub fn load(&mut self) -> Option<Vec<Session>> {
        let found = locked(&self.found).take()?;
        let found = match found {
            Ok(found) => found,
            Err(reason) => {
                self.disk = Disk::Fails(reason);
                return None;
            }
        };
        self.disk = Disk::Works;
        let [history, bookmarks, tabs, settings, folders] = found.pieces;
        self.kept_settings = match settings.last() {
            Some(settings) => Settings::read(settings),
            None => (!found.has_lost_settings).then(Settings::default),
        };
        self.has_lost_settings = self.kept_settings.is_none();
        self.settings = self.kept_settings.clone().unwrap_or(Settings {
            keeps_history: false,
            ..Settings::default()
        });
        for [before, after] in std::mem::take(&mut self.changes) {
            self.settings.change(&before, &after);
        }
        if !self.settings.keeps_history {
            self.history.drop_new();
        }
        self.history.load(&history, now());
        self.forget_sites();
        self.bookmarks.load(&bookmarks, now());
        self.folders.load(&folders);
        self.has_news = true;
        if self.has_forgotten {
            self.write_tabs();
            return Some(Vec::new());
        }
        let last = tabs.last().map_or_else(Vec::new, |it| read_tabs(it));
        self.kept_tabs.clone_from(&last);
        let Some(first) = last.first() else {
            return Some(last);
        };
        if first.goes_on || self.settings.brings_tabs_back {
            return Some(last);
        }
        // Whatever was closed since the start comes back first.
        self.closed.insert(0, Closed::Windows(last));
        Some(Vec::new())
    }

    /// Returns those from before.
    pub fn choose(&mut self, settings: Settings) -> Settings {
        self.has_news = true;
        let before = std::mem::replace(&mut self.settings, settings);
        if self.settings.keeps_history && !before.keeps_history {
            // What the person did until now isn't kept.
            self.forget_sites();
        }
        if matches!(self.disk, Disk::Waits) {
            self.changes.push([before.clone(), self.settings.clone()]);
        }
        before
    }

    /// Where to search, once it's known what the person wants.
    pub fn search(&self) -> Option<Search> {
        let has_chosen = |[before, after]: &[Settings; 2]| before.search != after.search;
        let waits = matches!(self.disk, Disk::Waits) && !self.changes.iter().any(has_chosen);
        (!waits).then_some(self.settings.search)
    }

    /// Whether the person has to say again if there is a history.
    pub fn has_lost_settings(&self) -> bool {
        self.has_lost_settings
    }

    /// The person has said it, so the settings can be written again.
    pub fn go_on_with(&mut self, keeps_history: bool) {
        self.has_lost_settings = false;
        self.choose(Settings {
            keeps_history,
            ..self.settings.clone()
        });
    }

    /// Why nothing is kept, if that's so.
    pub fn problem(&self) -> Option<&str> {
        match &self.disk {
            Disk::Fails(reason) => Some(reason),
            _ => None,
        }
    }

    /// Takes in which files could be written. Returns whether the person has to hear that one can't.
    pub fn look(&mut self) -> bool {
        let was_right = self.lacking.is_empty();
        for (name, is_right) in std::mem::take(&mut *locked(&self.reports)) {
            if is_right {
                self.lacking.remove(&name);
            } else {
                self.lacking.insert(name);
                self.has_news = true;
                self.next = Instant::now() + LONG_PAUSE;
            }
        }
        was_right && self.lacks_something()
    }

    /// Whether the files aren't as they should be at the moment.
    pub fn lacks_something(&self) -> bool {
        !self.lacking.is_empty()
    }

    pub fn is_private(&self) -> bool {
        matches!(self.disk, Disk::Private)
    }

    /// Whether the disk was read, or can't be.
    pub fn is_ready(&self) -> bool {
        !matches!(self.disk, Disk::Waits)
    }

    /// Whether what is here outlives the browser.
    pub fn works(&self) -> bool {
        matches!(self.disk, Disk::Works)
    }

    /// The person was on another page, or has marked one.
    pub fn has_changed(&mut self) {
        self.has_news = true;
    }

    /// Adds bookmarks from elsewhere, each with its folder. Returns how many are new.
    pub fn add_bookmarks(&mut self, found: &[(Place, String)]) -> usize {
        let mut count = 0;
        for (place, folder) in found {
            if self.bookmarks.add(place.clone()) {
                self.folders.put(&place.address, folder);
                count += 1;
            }
        }
        self.has_news |= count > 0;
        count
    }

    pub fn set_tabs(&mut self, tabs: Vec<Session>) {
        if self.tabs != tabs {
            self.tabs = tabs;
            self.has_news = true;
        }
    }

    pub fn close(&mut self, address: Option<&Url>) {
        let Some(address) = address.and_then(places::to_keep) else {
            return;
        };
        self.push_closed(Closed::Tab(Session {
            addresses: vec![address],
            ..Session::default()
        }));
    }

    /// One of several windows closes.
    pub fn close_window(&mut self, tabs: Session) {
        if !tabs.addresses.is_empty() {
            self.push_closed(Closed::Windows(vec![tabs]));
        }
    }

    fn push_closed(&mut self, closed: Closed) {
        if self.closed.len() == MOST_CLOSED {
            self.closed.remove(0);
        }
        self.closed.push(closed);
    }

    pub fn reopen(&mut self) -> Option<Closed> {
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
        self.forget_sites();
        self.closed.clear();
        self.kept_tabs = self.tabs.clone();
        if self.works() {
            self.write_tabs();
        } else {
            self.has_forgotten = true;
        }
        self.has_news = true;
    }

    /// The websites that aren't on the start page or have their own zoom tell where the person was, too.
    /// So only those stay that are still in the history.
    pub fn forget_sites(&mut self) {
        let sites = self.history.sites();
        let settings = &mut self.settings;
        settings.not_at_start.retain(|site| sites.contains(site));
        settings.zooms.retain(|site, _| sites.contains(site));
    }

    /// Writes what is new, if it's time for that. Returns when it's time next.
    pub fn follow(&mut self) -> Option<Instant> {
        if !self.has_news || !self.works() && self.lacking.is_empty() {
            return None;
        }
        if Instant::now() < self.next {
            return Some(self.next);
        }
        self.write();
        None
    }

    fn write(&mut self) {
        self.has_news = false;
        self.next = Instant::now() + PAUSE;
        if !self.works() {
            // Nothing else is written then.
            self.next += LONG_PAUSE;
            return self.keeper.forget();
        }
        let lacks = |name| self.lacking.contains(&name);
        self.history
            .write(&self.keeper, now(), lacks(Name::History));
        self.bookmarks
            .write(&self.keeper, now(), lacks(Name::Bookmarks));
        if let Some(folders) = self.folders.write(&self.bookmarks, lacks(Name::Folders)) {
            self.keeper.replace(Name::Folders, folders);
        }
        let mut settings = self.settings.clone();
        if !settings.keeps_history {
            // They tell where the person was.
            settings.zooms.clear();
        }
        let is_new = self.kept_settings.as_ref() != Some(&settings) || lacks(Name::Settings);
        if is_new && !self.has_lost_settings {
            self.keeper.replace(Name::Settings, settings.write());
            self.kept_settings = Some(settings);
        }
        // Without any page there is nothing to come back to, and the last ones still can.
        if self.tabs != self.kept_tabs && !self.tabs.is_empty() {
            self.kept_tabs = self.tabs.clone();
            self.write_tabs();
        } else if lacks(Name::Tabs) {
            self.write_tabs();
        }
    }

    fn write_tabs(&self) {
        self.keeper
            .replace(Name::Tabs, encode_tabs(&self.kept_tabs));
    }

    /// The browser ends. If it only starts again, the tabs come back then.
    pub fn finish(&mut self, goes_on: bool) {
        self.look();
        if self.works() {
            if let Some(first) = self.tabs.first_mut() {
                first.goes_on = goes_on;
            }
            self.write();
        } else if self.lacks_something() {
            // The other browser may have ended since the last try.
            self.keeper.forget();
        }
        if self.works() || self.has_forgotten {
            self.keeper.finish();
        }
    }
}

/// Older versions only know the first window, and read no further.
fn encode_tabs(windows: &[Session]) -> Vec<u8> {
    let (first, others) = match windows {
        [first, others @ ..] => (first, others),
        [] => (&Session::default(), windows),
    };
    let groups: Vec<_> = windows.iter().map(|window| &window.groups).collect();
    postcard::to_allocvec(&(first, others, groups)).expect("this can always be written")
}

/// Older versions have written only one window, or no groups.
fn read_tabs(written: &[u8]) -> Vec<Session> {
    let Ok((first, others)) = postcard::take_from_bytes::<Session>(written) else {
        return Vec::new();
    };
    let mut windows = vec![first];
    if let Ok((others, groups)) = postcard::take_from_bytes::<Vec<_>>(others) {
        windows.extend(others);
        let groups = postcard::from_bytes::<Vec<_>>(groups).unwrap_or_default();
        for (window, groups) in windows.iter_mut().zip(groups) {
            window.groups = groups;
        }
    }
    windows.retain(|window| !window.addresses.is_empty());
    windows
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc::channel;

    use super::*;
    use crate::keep::FORGOTTEN;
    use crate::places::Cause;

    #[test]
    fn private_windows_dont_know_the_words_of_the_person() {
        let own_words = ["blorfo".to_owned()].into();
        let settings = Settings {
            own_words,
            ..Settings::default()
        };
        assert!(Memory::private(settings).settings.own_words.is_empty());
    }

    /// What the browser remembers in this folder. The disk is only read once `now` is called.
    fn start(folder: &Path) -> (Memory, impl FnOnce(&mut Memory) + use<>) {
        let (open, may_open) = channel();
        let (wake, woken) = channel();
        let folder = folder.to_owned();
        let ask = move |_: &Path| {
            let _ = may_open.recv();
            Ok([1; 32].into())
        };
        let memory = Memory::with(
            |tell, report| Keeper::start_in(Some(folder), ask, tell, report),
            move || {
                let _ = wake.send(());
            },
        );
        let read = move |memory: &mut Memory| {
            open.send(()).unwrap();
            // It also wakes up for what was written.
            while memory.load().is_none() {
                woken.recv().unwrap();
            }
        };
        (memory, read)
    }

    fn visit(memory: &mut Memory, address: &str) {
        let url = Url::parse(address).unwrap();
        memory.history.visit(&url, "", now(), Cause::Person);
        memory.has_changed();
    }

    /// Changes the settings as the person does.
    fn change(memory: &mut Memory, change: impl FnOnce(&mut Settings)) {
        let mut settings = memory.settings.clone();
        change(&mut settings);
        memory.choose(settings);
    }

    #[test]
    fn early_changes_leave_what_was_chosen_before() {
        let folder = tempfile::tempdir().unwrap();
        let (mut memory, read) = start(folder.path());
        read(&mut memory);
        visit(&mut memory, "https://before.test/");
        change(&mut memory, |settings| {
            settings.keeps_history = false;
            settings.search = Search::Startpage;
        });
        memory.finish(false);

        let (mut memory, read) = start(folder.path());
        assert_eq!(memory.search(), None);
        visit(&mut memory, "https://early.test/");
        change(&mut memory, |settings| {
            settings.with_ads.insert("a.example".into());
        });
        read(&mut memory);
        assert_eq!(memory.search(), Some(Search::Startpage));
        // The person had turned the history off, which this page came too early for.
        assert_eq!(memory.history.list("").len(), 1);
        assert_eq!(memory.history.list("before").len(), 1);
        memory.finish(false);

        let (mut memory, read) = start(folder.path());
        change(&mut memory, |settings| settings.search = Search::Brave);
        assert_eq!(memory.search(), Some(Search::Brave));
        read(&mut memory);
        let expected = Settings {
            keeps_history: false,
            search: Search::Brave,
            with_ads: ["a.example".into()].into(),
            ..Settings::default()
        };
        assert_eq!(memory.settings, expected);
        assert_eq!(memory.history.list("").len(), 1);
    }

    /// Waits for the keeper, and lets the next try come now.
    fn look_until(memory: &mut Memory, is_it: impl Fn(&Memory) -> bool) {
        let end = Instant::now() + Duration::from_secs(60);
        while !is_it(memory) {
            assert!(Instant::now() < end, "it never got there");
            std::thread::sleep(Duration::from_millis(10));
            memory.look();
        }
        memory.next = Instant::now();
    }

    #[test]
    fn what_could_not_be_written_comes_later() {
        let folder = tempfile::tempdir().unwrap();
        let files = [Name::History, Name::Bookmarks, Name::Settings];
        let paths = ["history", "bookmarks", "settings"].map(|name| folder.path().join(name));
        let (mut memory, read) = start(folder.path());
        read(&mut memory);
        visit(&mut memory, "https://gone.test/");
        memory.follow();
        look_until(&mut memory, |_| paths[0].exists());

        // A folder in the place of a file can't be written, as if the disk was full.
        fs::remove_file(&paths[0]).unwrap();
        paths.iter().for_each(|path| fs::create_dir(path).unwrap());
        visit(&mut memory, "https://first.test/");
        let marked = Url::parse("https://marked.test/").unwrap();
        memory.bookmarks.visit(&marked, "", now(), Cause::Person);
        change(&mut memory, |settings| settings.zoom = 90);
        memory.follow();
        look_until(&mut memory, |it| it.lacking == files.into());

        visit(&mut memory, "https://second.test/");
        memory.history.remove("https://gone.test/");
        paths.iter().for_each(|path| fs::remove_dir(path).unwrap());
        memory.follow();
        look_until(&mut memory, |it| !it.lacks_something());
        visit(&mut memory, "https://third.test/");
        memory.finish(false);

        let (mut memory, read) = start(folder.path());
        read(&mut memory);
        let mut visited: Vec<_> = memory.history.iter().map(|it| &*it.address).collect();
        visited.sort_unstable();
        let expected = [
            "https://first.test/",
            "https://second.test/",
            "https://third.test/",
        ];
        assert_eq!(visited, expected);
        assert!(memory.bookmarks.has(&marked));
        assert_eq!(memory.settings.zoom, 90);
    }

    #[test]
    fn older_versions_and_this_one_read_the_tabs_of_each_other() {
        let window = |address: &str| Session {
            addresses: vec![address.into()],
            goes_on: true,
            ..Session::default()
        };
        let old = postcard::to_allocvec(&window("a")).unwrap();
        assert_eq!(read_tabs(&old), [window("a")]);
        let windows = [window("a"), window("b"), window("c")];
        let new = encode_tabs(&windows);
        assert_eq!(read_tabs(&new), windows);
        assert_eq!(postcard::from_bytes::<Session>(&new), Ok(window("a")));
        let mut windows = windows;
        windows[1].groups = vec![Grouped {
            name: "Trip".into(),
            count: 1,
            ..Grouped::default()
        }];
        let new = encode_tabs(&windows);
        assert_eq!(read_tabs(&new), windows);
        type Older = (Session, Vec<Session>);
        let (first, mut others): Older = postcard::from_bytes(&new).unwrap();
        assert_eq!(first, windows[0]);
        others.push(first);
        windows[1].groups.clear();
        assert_eq!(others[0], windows[1]);
        assert_eq!(read_tabs(&encode_tabs(&[])), []);
        assert_eq!(read_tabs(&[]), []);
    }

    #[test]
    fn the_last_try_to_forget_comes_at_the_end() {
        let folder = tempfile::tempdir().unwrap();
        let paths = ["history", "tabs"].map(|name| folder.path().join(name));
        paths.iter().for_each(|path| fs::write(path, "").unwrap());
        // Another browser has the files until this one ends, too.
        let other = fs::File::create(folder.path().join("lock")).unwrap();
        other.lock().unwrap();
        let (mut memory, _read) = start(folder.path());
        memory.forget_since(0);
        look_until(&mut memory, |it| it.lacking == FORGOTTEN.into());
        assert!(paths.iter().all(|path| path.exists()));
        drop(other);
        memory.finish(false);
        assert!(!paths.iter().any(|path| path.exists()));
    }

    #[test]
    fn forgetting_leaves_no_names_of_websites() {
        let folder = tempfile::tempdir().unwrap();
        let (mut memory, read) = start(folder.path());
        read(&mut memory);
        visit(&mut memory, "http://a.test:8080/");
        change(&mut memory, |settings| {
            let sites = ["http://a.test:8080/", "https://gone.test/"].map(places::site);
            settings.not_at_start.extend(sites.clone());
            settings.zooms.extend(sites.map(|site| (site, 150)));
        });
        memory.forget_since(now() + 9);
        assert_eq!(memory.settings.not_at_start, ["a.test".into()].into());
        assert_eq!(memory.settings.zooms, [("a.test".into(), 150)].into());
        memory.finish(false);

        // Before the disk has been read.
        let (mut memory, read) = start(folder.path());
        memory.forget_since(0);
        read(&mut memory);
        assert_eq!(memory.settings, Settings::default());
        memory.finish(false);
        let (mut memory, read) = start(folder.path());
        read(&mut memory);
        assert_eq!(memory.settings, Settings::default());

        // Without a history, they only last until the end.
        change(&mut memory, |settings| {
            settings.keeps_history = false;
            settings.zooms.insert("a.test".into(), 150);
        });
        assert_eq!(memory.settings.zooms.len(), 1);
        memory.write();
        let settings = memory.kept_settings.clone().unwrap();
        assert!(!settings.keeps_history && settings.zooms.is_empty());
        change(&mut memory, |settings| settings.keeps_history = true);
        memory.finish(false);
        let settings = memory.kept_settings.take().unwrap();
        assert!(settings.keeps_history && settings.zooms.is_empty());
    }

    #[test]
    fn imported_bookmarks_come_back_with_their_folders() {
        let folder = tempfile::tempdir().unwrap();
        let bookmark = |name: &str, folder: &str| {
            let url = Url::parse(&format!("https://{name}.test")).unwrap();
            (Place::imported(&url, name, 5).unwrap(), folder.to_owned())
        };
        let (mut memory, read) = start(folder.path());
        read(&mut memory);
        let found = [
            bookmark("b", "Work"),
            bookmark("a", "Work"),
            bookmark("c", ""),
        ];
        assert_eq!(memory.add_bookmarks(&found), 3);
        // The one that is here stays where it is.
        assert_eq!(memory.add_bookmarks(&[bookmark("a", "Home")]), 0);
        memory.finish(false);

        let (mut memory, read) = start(folder.path());
        read(&mut memory);
        let sorted = memory.folders.sort(&memory.bookmarks);
        let titles = |places: &[&Place]| places.iter().map(|it| it.title.clone()).collect();
        let work: Vec<String> = titles(&sorted.folders[0].1);
        let others: Vec<String> = titles(&sorted.others);
        assert_eq!(
            (work, others),
            (vec!["b".into(), "a".into()], vec!["c".into()])
        );
        assert_eq!(sorted.folders.len(), 1);
    }

    #[test]
    fn lost_settings_keep_no_history_until_the_person_says_so() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("settings");
        let again = || {
            let (mut memory, read) = start(folder.path());
            visit(&mut memory, "https://early.test/");
            read(&mut memory);
            memory
        };
        // Nothing was there, so nothing is lost.
        let mut memory = again();
        assert!(!memory.has_lost_settings() && memory.settings.keeps_history);
        memory.history.remove("https://early.test/");
        change(&mut memory, |settings| settings.zoom = 90);
        memory.finish(false);

        let whole = fs::read(&file).unwrap();
        for left in [whole.len() - 1, 0] {
            fs::write(&file, &whole[..left]).unwrap();
            // It asks again at the next start if the person has closed the browser instead.
            for _ in 0..2 {
                let mut memory = again();
                assert!(memory.has_lost_settings() && !memory.settings.keeps_history);
                assert!(memory.history.list("").is_empty());
                memory.finish(false);
            }
        }
        for keeps_history in [true, false] {
            let _ = fs::write(&file, "?");
            let mut memory = again();
            change(&mut memory, |settings| {
                settings.zooms.insert("early.test".into(), 150);
            });
            memory.go_on_with(keeps_history);
            memory.finish(false);
            assert!(memory.kept_settings.take().unwrap().zooms.is_empty());
            let memory = again();
            assert!(!memory.has_lost_settings());
            assert_eq!(memory.settings.keeps_history, keeps_history);
        }
    }
}
