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
    /// It stays small, before all others.
    pub is_pinned: bool,
    /// The person doesn't want to hear it.
    pub is_muted: bool,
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
        *self = Self {
            is_pinned: self.is_pinned,
            is_muted: self.is_muted,
            ..Self::new(self.number)
        };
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
            is_pinned: false,
            is_muted: false,
        }
    }
}

impl<Page> Tabs<Page> {
    pub fn new() -> Self {
        Self::after(0)
    }

    /// The numbers of these tabs come after `last`.
    pub fn after(last: u64) -> Self {
        let last_number = last + 1;
        Self {
            all: vec![Tab::new(last_number)],
            front: 0,
            last_number,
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
        self.front = (self.front + 1).max(self.pinned());
        self.all.insert(self.front, Tab::new(self.last_number));
    }

    /// How many are pinned.
    fn pinned(&self) -> usize {
        self.all.iter().take_while(|tab| tab.is_pinned).count()
    }

    /// Pins a tab after the other pinned ones, or puts it before all that aren't.
    pub fn pin(&mut self, number: u64, is_pinned: bool) {
        if let Some(place) = self.place(number) {
            self.all[place].is_pinned = is_pinned;
            self.arrange(|_, tab| !tab.is_pinned);
        }
    }

    /// Puts a tab in another place. Those that are pinned stay before the others.
    pub fn move_to(&mut self, number: u64, to: usize) {
        let Some(from) = self.place(number) else {
            return;
        };
        let pinned = self.pinned();
        let last = if self.all[from].is_pinned {
            pinned - 1
        } else {
            self.all.len() - 1
        };
        let to = to.clamp(if from < pinned { 0 } else { pinned }, last);
        let moves = |place: usize| match place {
            _ if place == from => to,
            _ if from < place && place <= to => place - 1,
            _ if to <= place && place < from => place + 1,
            _ => place,
        };
        self.arrange(|place, _| moves(place));
    }

    /// Moves the one in front by so many places.
    pub fn shift(&mut self, by: isize) {
        let to = self.front.saturating_add_signed(by);
        self.move_to(self.front().number, to);
    }

    /// Sorts them, and the same one stays in front.
    fn arrange<K: Ord>(&mut self, key: impl Fn(usize, &Tab<Page>) -> K) {
        let front = self.front().number;
        let mut all: Vec<_> = std::mem::take(&mut self.all)
            .into_iter()
            .enumerate()
            .map(|(place, tab)| (key(place, &tab), tab))
            .collect();
        all.sort_by(|one, other| one.0.cmp(&other.0));
        self.all = all.into_iter().map(|(_, tab)| tab).collect();
        self.show(front);
    }

    /// Those that the menu of a tab can close with it: all others, or those after it. Pinned ones
    /// stay.
    pub fn others(&self, number: u64, only_after: bool) -> Vec<u64> {
        let after = self.all.iter().skip_while(|tab| tab.number != number);
        let all = if only_after {
            after.skip(1).collect::<Vec<_>>()
        } else {
            self.all.iter().collect()
        };
        let all = all.into_iter().filter(|tab| !tab.is_pinned);
        let all = all.map(|tab| tab.number);
        all.filter(|other| *other != number).collect()
    }

    /// Puts a tab for a page that another one has opened next to that one. Returns its number.
    pub fn open_for(&mut self, opener: u64, page: Page) -> u64 {
        self.last_number += 1;
        let place = self.place(opener).unwrap_or(self.front);
        // After those that the same page has opened before.
        let others = self.all[place + 1..].iter();
        let others = others.take_while(|tab| tab.opener == Some(opener)).count();
        let place = (place + 1 + others).max(self.pinned());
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
    /// among them of the one to show, and the first `pinned` ones were pinned.
    pub fn restore(
        &mut self,
        addresses: impl Iterator<Item = Url>,
        front: Option<usize>,
        pinned: usize,
    ) {
        let is_empty = |tab: &Tab<Page>| tab.page.is_none() && tab.opened.is_none();
        let mut before = self.all.len();
        for (place, address) in addresses.enumerate() {
            self.last_number += 1;
            let mut tab = Tab::new(self.last_number);
            tab.opened = Some(address);
            tab.is_pinned = place < pinned;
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
        self.arrange(|_, tab| !tab.is_pinned);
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
        tabs.restore(std::iter::empty(), Some(0), 0);
        assert_eq!(numbers(&tabs), (vec![1], 1));
        // The empty tab makes room for them.
        tabs.restore(addresses(), Some(1), 0);
        assert_eq!(numbers(&tabs), (vec![2, 3, 4], 3));
        assert_eq!(tabs.front().opened, addresses().nth(1));
        tabs.restore(addresses().take(1), Some(7), 0);
        assert_eq!(numbers(&tabs), (vec![2, 3, 4, 5], 5));
        tabs.restore(addresses().take(1), None, 0);
        assert_eq!(numbers(&tabs), (vec![2, 3, 4, 5, 6], 5));
        // Pinned ones come before those that the person has opened in the meantime.
        tabs.restore(addresses(), None, 2);
        assert_eq!(numbers(&tabs), (vec![7, 8, 2, 3, 4, 5, 6, 9], 5));
    }

    #[test]
    fn pinned_tabs_stay_before_the_others() {
        let mut tabs = Tabs::new();
        (0..4).for_each(|_| tabs.open());
        tabs.pin(4, true);
        tabs.pin(2, true);
        assert_eq!(numbers(&tabs), (vec![4, 2, 1, 3, 5], 5));
        for (number, to, expected) in [
            (5, 0, vec![4, 2, 5, 1, 3]),
            (4, 9, vec![2, 4, 5, 1, 3]),
            (5, 3, vec![2, 4, 1, 5, 3]),
            (1, 9, vec![2, 4, 5, 3, 1]),
            (2, 0, vec![2, 4, 5, 3, 1]),
            (8, 0, vec![2, 4, 5, 3, 1]),
        ] {
            tabs.move_to(number, to);
            assert_eq!(numbers(&tabs), (expected, 5), "{number} to {to}");
        }
        assert_eq!(tabs.others(5, true), [3, 1]);
        assert_eq!(tabs.others(3, false), [5, 1]);
        assert_eq!(tabs.others(2, true), [5, 3, 1]);
        // New ones never open between them.
        tabs.show(2);
        tabs.open();
        assert_eq!(numbers(&tabs), (vec![2, 4, 6, 5, 3, 1], 6));
        assert_eq!(tabs.open_for(2, ()), 7);
        assert_eq!(numbers(&tabs), (vec![2, 4, 7, 6, 5, 3, 1], 6));
        tabs.pin(2, false);
        assert_eq!(numbers(&tabs), (vec![4, 2, 7, 6, 5, 3, 1], 6));
        tabs.front_mut().empty();
        tabs.pin(6, true);
        tabs.front_mut().empty();
        assert_eq!(numbers(&tabs), (vec![4, 6, 2, 7, 5, 3, 1], 6));
        assert!(tabs.front().is_pinned);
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
