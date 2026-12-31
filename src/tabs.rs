//! The tabs of a window, and which one is in front.

use url::Url;

use crate::places::Cause;
use crate::shown_text::Address;

/// There is always at least one tab.
pub struct Tabs<Page> {
    all: Vec<Tab<Page>>,
    front: usize,
    last_number: u64,
}

pub struct Tab<Page> {
    /// No other tab ever gets the same one.
    pub number: u64,
    /// A new tab has none, so it costs nothing until the person opens an address in it.
    pub page: Option<Page>,
    /// What the person opened here last.
    pub opened: Option<Url>,
    /// Nothing has come of that yet.
    pub is_waiting: bool,
    /// The address that the history has already.
    pub visited: Option<Url>,
    /// Who the next address comes from.
    pub cause: Cause,
    /// The number of the tab whose page opened this one.
    pub opener: Option<u64>,
    pub files: Files,
}

/// What came of files from a tab since the person last did something in it. One click may save one
/// file, and a page may ask once for more.
#[derive(Default)]
pub struct Files {
    has_saved: bool,
    has_asked: bool,
}

/// What to do with a file that a tab got.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Save,
    Ask,
    Refuse,
}

impl Files {
    pub fn judge(&mut self, was_chosen: bool) -> Verdict {
        if was_chosen && !std::mem::replace(&mut self.has_saved, true) {
            Verdict::Save
        } else if !std::mem::replace(&mut self.has_asked, true) {
            Verdict::Ask
        } else {
            Verdict::Refuse
        }
    }
}

impl<Page> Tab<Page> {
    /// Nothing is left but its place.
    pub fn empty(&mut self) {
        *self = Self::new(self.number);
    }

    /// The person does something here.
    pub fn begin_deed(&mut self) {
        self.files = Files::default();
        // An address that they've typed can still be on its way. It never arrives if it's a file, or if
        // they stop it.
        if self.cause == Cause::Page || !self.is_waiting {
            self.cause = Cause::Person;
        }
    }

    /// Who this new address comes from. What the person did before counts only once.
    pub fn take_cause(&mut self, url: &Url) -> Cause {
        let site = |url: &Url| Address::of(url).site;
        let is_of = |other: &Option<Url>| other.as_ref().is_some_and(|it| site(it) == site(url));
        if self.cause == Cause::Address && !is_of(&self.opened) {
            // The page before can still change its own address until the typed one arrives.
            if is_of(&self.visited) {
                return Cause::Page;
            }
            // What another site makes of the way there isn't what the person typed.
            self.cause = Cause::Person;
        }
        std::mem::take(&mut self.cause)
    }

    fn new(number: u64) -> Self {
        Self {
            number,
            page: None,
            opened: None,
            is_waiting: false,
            visited: None,
            cause: Cause::Page,
            opener: None,
            files: Files::default(),
        }
    }
}

impl<Page> Tabs<Page> {
    pub fn new() -> Self {
        Self {
            all: vec![Tab::new(1)],
            front: 0,
            last_number: 1,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Tab<Page>> {
        self.all.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Tab<Page>> {
        self.all.iter_mut()
    }

    pub fn front(&self) -> &Tab<Page> {
        &self.all[self.front]
    }

    pub fn front_mut(&mut self) -> &mut Tab<Page> {
        &mut self.all[self.front]
    }

    /// The tab with this page.
    pub fn of(&mut self, page: &Page) -> Option<&mut Tab<Page>>
    where
        Page: PartialEq,
    {
        self.iter_mut().find(|tab| tab.page.as_ref() == Some(page))
    }

    /// Opens an empty tab next to the one in front, and shows it.
    pub fn open(&mut self) {
        self.last_number += 1;
        self.front += 1;
        self.all.insert(self.front, Tab::new(self.last_number));
    }

    /// Puts a tab for a page that another one has opened next to that one. Returns its number.
    pub fn open_for(&mut self, opener: u64, page: Page) -> u64 {
        self.last_number += 1;
        let place = self.place(opener).unwrap_or(self.front);
        // After those that the same page has opened before.
        let others = self.all[place + 1..].iter();
        let others = others.take_while(|tab| tab.opener == Some(opener)).count();
        let place = place + 1 + others;
        let mut tab = Tab::new(self.last_number);
        tab.page = Some(page);
        tab.opener = Some(opener);
        self.all.insert(place, tab);
        if place <= self.front {
            self.front += 1;
        }
        self.last_number
    }

    /// Adds tabs that only load their address once the person looks at them. `front` is the place
    /// among them of the one to show.
    pub fn restore(&mut self, addresses: impl Iterator<Item = Url>, front: Option<usize>) {
        let is_empty = |tab: &Tab<Page>| tab.page.is_none() && tab.opened.is_none();
        let mut before = self.all.len();
        for address in addresses {
            self.last_number += 1;
            let mut tab = Tab::new(self.last_number);
            tab.opened = Some(address);
            self.all.push(tab);
        }
        if self.all.len() == before {
            return;
        }
        if let Some(front) = front {
            if before == 1 && is_empty(&self.all[0]) {
                self.all.remove(0);
                before = 0;
            }
            self.front = (before + front).min(self.all.len() - 1);
        }
    }

    pub fn show(&mut self, number: u64) {
        if let Some(place) = self.place(number) {
            self.front = place;
        }
    }

    /// Shows the tab in this place, or the last one if there are fewer.
    pub fn show_place(&mut self, place: usize) {
        self.front = place.min(self.all.len() - 1);
    }

    /// Goes on by so many places, and around at the ends.
    pub fn step(&mut self, by: isize) {
        let count = self.all.len() as isize;
        self.front = (self.front as isize + by).rem_euclid(count) as usize;
    }

    /// If it was in front, the next one takes its place. Returns false if it's the last one, which
    /// stays.
    pub fn close(&mut self, number: u64) -> bool {
        if self.all.len() == 1 {
            return false;
        }
        if let Some(place) = self.place(number) {
            self.all.remove(place);
            if place < self.front || self.front == self.all.len() {
                self.front -= 1;
            }
        }
        true
    }

    fn place(&self, number: u64) -> Option<usize> {
        self.all.iter().position(|tab| tab.number == number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_saves_one_file_for_each_click_and_asks_once() {
        let mut files = Files::default();
        let all = [true, true, true, false].map(|was_chosen| files.judge(was_chosen));
        let refuse = Verdict::Refuse;
        assert_eq!(all, [Verdict::Save, Verdict::Ask, refuse, Verdict::Refuse]);
        files = Files::default();
        assert_eq!(files.judge(false), Verdict::Ask);
        assert_eq!(files.judge(true), Verdict::Save);
        assert_eq!(files.judge(false), Verdict::Refuse);
    }

    fn numbers(tabs: &Tabs<()>) -> (Vec<u64>, u64) {
        let all = tabs.iter().map(|tab| tab.number).collect();
        (all, tabs.front().number)
    }

    #[test]
    fn a_new_tab_opens_next_to_the_one_in_front() {
        let mut tabs = Tabs::new();
        tabs.open();
        tabs.open();
        assert_eq!(numbers(&tabs), (vec![1, 2, 3], 3));
        tabs.show(1);
        tabs.open();
        assert_eq!(numbers(&tabs), (vec![1, 4, 2, 3], 4));
    }

    #[test]
    fn tabs_that_a_page_opens_stay_beside_it_in_order() {
        let mut tabs = Tabs::new();
        tabs.open();
        assert_eq!((tabs.open_for(1, ()), tabs.open_for(1, ())), (3, 4));
        assert_eq!(numbers(&tabs), (vec![1, 3, 4, 2], 2));
        tabs.show(1);
        assert_eq!(tabs.open_for(3, ()), 5);
        assert_eq!(numbers(&tabs), (vec![1, 3, 5, 4, 2], 1));
    }

    #[test]
    fn tabs_from_before_come_back_in_order() {
        let addresses = || (1..=3).map(|it| Url::parse(&format!("https://{it}.test/")).unwrap());
        let mut tabs = Tabs::<()>::new();
        tabs.restore(std::iter::empty(), Some(0));
        assert_eq!(numbers(&tabs), (vec![1], 1));
        // The empty tab makes room for them.
        tabs.restore(addresses(), Some(1));
        assert_eq!(numbers(&tabs), (vec![2, 3, 4], 3));
        assert_eq!(tabs.front().opened, addresses().nth(1));
        tabs.restore(addresses().take(1), Some(7));
        assert_eq!(numbers(&tabs), (vec![2, 3, 4, 5], 5));
        tabs.restore(addresses().take(1), None);
        assert_eq!(numbers(&tabs), (vec![2, 3, 4, 5, 6], 5));
    }

    #[test]
    fn another_tab_comes_to_the_front_when_one_closes() {
        let mut tabs = Tabs::new();
        (0..4).for_each(|_| tabs.open());
        tabs.show(3);
        assert!(tabs.close(3));
        assert_eq!(numbers(&tabs), (vec![1, 2, 4, 5], 4));
        assert!(tabs.close(1));
        assert!(tabs.close(1));
        assert_eq!(numbers(&tabs), (vec![2, 4, 5], 4));
        assert!(tabs.close(5) && tabs.close(4));
        assert_eq!(numbers(&tabs), (vec![2], 2));
        assert!(!tabs.close(2));
        // Numbers don't come again, or an old click could close a new tab.
        tabs.open();
        assert_eq!(numbers(&tabs), (vec![2, 6], 6));
    }

    #[test]
    fn going_through_the_tabs_ends_nowhere() {
        let mut tabs = Tabs::<()>::new();
        tabs.step(1);
        (0..2).for_each(|_| tabs.open());
        let mut front = |by| {
            tabs.step(by);
            tabs.front().number
        };
        assert_eq!([front(1), front(1), front(-1), front(-1)], [1, 2, 1, 3]);
        tabs.show_place(0);
        assert_eq!(tabs.front().number, 1);
        tabs.show_place(8);
        assert_eq!(tabs.front().number, 3);
    }

    #[test]
    fn a_typed_address_counts_when_it_arrives() {
        let url = |text| Url::parse(text).unwrap();
        let mut tab = Tab::<()>::new(1);
        tab.visited = Some(url("https://old.test/"));
        tab.opened = Some(url("https://bank.test/"));
        tab.cause = Cause::Address;
        // The page before still changes its own.
        let own = url("https://old.test/#2");
        assert_eq!(tab.take_cause(&own), Cause::Page);
        tab.visited = Some(own);
        let arrived = url("https://www.bank.test/start");
        assert_eq!(tab.take_cause(&arrived), Cause::Address);
        assert_eq!(tab.take_cause(&arrived), Cause::Page);
        // The server sends the browser to another site.
        tab.cause = Cause::Address;
        assert_eq!(tab.take_cause(&url("https://other.test/")), Cause::Person);
        assert_eq!(tab.take_cause(&url("https://bank.test/")), Cause::Page);
        // A click on the page before doesn't change what is on its way, but does once it's a file.
        tab.cause = Cause::Address;
        for (is_waiting, cause) in [(true, Cause::Address), (false, Cause::Person)] {
            tab.is_waiting = is_waiting;
            tab.begin_deed();
            assert_eq!(tab.cause, cause);
        }
    }
}
