//! The tabs of a window, and which one is in front.

use url::Url;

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
    /// The number of the tab whose page opened this one.
    pub opener: Option<u64>,
}

impl<Page> Tab<Page> {
    /// Nothing is left but its place.
    pub fn empty(&mut self) {
        *self = Self::new(self.number);
    }

    fn new(number: u64) -> Self {
        Self {
            number,
            page: None,
            opened: None,
            is_waiting: false,
            opener: None,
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
        (self.all.iter_mut()).find(|tab| tab.page.as_ref() == Some(page))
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
}
