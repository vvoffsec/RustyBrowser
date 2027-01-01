//! The tabs of a window, and which one is in front.

use url::Url;

use crate::places::Cause;
use crate::shown_text::Address;

/// There is always at least one tab.
pub struct Tabs<Page> {
    all: Vec<Tab<Page>>,
    front: usize,
    last_number: u64,
    groups: Vec<Group>,
}

/// Tabs that belong together. They stand side by side, and none of them is pinned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Group {
    /// No tab and no other group ever gets the same one.
    pub number: u64,
    pub name: String,
    /// Its place in the list of colors.
    pub color: usize,
    /// Only the name can be seen, so none of its tabs is in front.
    pub is_folded: bool,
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
    /// The number of its group.
    pub group: Option<u64>,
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
            group: self.group,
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
            group: None,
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
            groups: Vec::new(),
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

    /// Opens an empty tab next to the one in front and in its group, and shows it.
    pub fn open(&mut self) {
        self.last_number += 1;
        let mut tab = Tab::new(self.last_number);
        tab.group = self.front().group;
        self.front = (self.front + 1).max(self.pinned());
        self.all.insert(self.front, tab);
    }

    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn group_mut(&mut self, number: u64) -> Option<&mut Group> {
        self.groups.iter_mut().find(|group| group.number == number)
    }

    /// The tabs of a group.
    pub fn in_group(&self, group: u64) -> Vec<u64> {
        let all = self.all.iter().filter(|tab| tab.group == Some(group));
        all.map(|tab| tab.number).collect()
    }

    fn is_hidden(&self, tab: &Tab<Page>) -> bool {
        let mut groups = self.groups.iter();
        groups.any(|group| group.is_folded && tab.group == Some(group.number))
    }

    /// Begins a group with this tab, in the first of so many colors that no other group has. Returns
    /// its number.
    pub fn begin_group(&mut self, tab: u64, colors: usize) -> Option<u64> {
        self.place(tab)?;
        self.last_number += 1;
        let is_free = |color: &usize| self.groups.iter().all(|group| group.color != *color);
        self.groups.push(Group {
            number: self.last_number,
            color: (0..colors).find(is_free).unwrap_or(0),
            ..Group::default()
        });
        self.join(tab, Some(self.last_number));
        Some(self.last_number)
    }

    /// Puts a tab at the end of a group, or takes it out of its own.
    pub fn join(&mut self, number: u64, group: Option<u64>) {
        let is_there = group.is_none_or(|group| self.groups.iter().any(|it| it.number == group));
        let Some(place) = self.place(number).filter(|_| is_there) else {
            return;
        };
        let last = std::mem::replace(&mut self.all[place].group, group);
        if last == group {
            return;
        }
        self.all[place].is_pinned &= group.is_none();
        let is_in = |one: Option<u64>| move |tab: &Tab<Page>| one.is_some() && tab.group == one;
        // The first one of a group comes out before it, and all others after it.
        let is_first = place == 0 || self.all[place - 1].group != last;
        let mut to = place;
        if !is_first && let Some(end) = self.all.iter().rposition(is_in(last)) {
            to = to.max(end);
        }
        let others = self.all.iter().enumerate();
        let others = others.filter(|(other, tab)| *other != place && is_in(group)(tab));
        if let Some((end, _)) = others.last() {
            to = if end < place { end + 1 } else { end };
        }
        self.put(place, to);
        self.arrange(|_, tab| !tab.is_pinned);
        self.look_at_groups();
    }

    /// The tabs of this group stay, but don't belong together any more.
    pub fn end_group(&mut self, group: u64) {
        for tab in self.iter_mut().filter(|tab| tab.group == Some(group)) {
            tab.group = None;
        }
        self.look_at_groups();
    }

    /// Hides the tabs of a group, or shows them again. If one of them is in front, the nearest other
    /// one takes its place. Returns false if there is none.
    pub fn fold(&mut self, number: u64, is_folded: bool) -> bool {
        if is_folded && self.front().group == Some(number) {
            let mut others = self.seen();
            others.retain(|place| self.all[*place].group != Some(number));
            let others = others.into_iter();
            let Some(nearest) = others.min_by_key(|place| place.abs_diff(self.front)) else {
                return false;
            };
            self.front = nearest;
        }
        if let Some(group) = self.group_mut(number) {
            group.is_folded = is_folded;
        }
        true
    }

    /// Moves a whole group past what is before it, or after it: a tab, or another group.
    pub fn move_group(&mut self, group: u64, is_forward: bool) {
        let all = self.in_group(group);
        let ends = [all.first(), all.last()].map(|tab| self.place(*tab?));
        let [Some(first), Some(last)] = ends else {
            return;
        };
        let other = if is_forward {
            self.all.get(last + 1)
        } else {
            first.checked_sub(1).map(|place| &self.all[place])
        };
        let Some(other) = other.filter(|tab| !tab.is_pinned) else {
            return;
        };
        let count = other.group.map_or(1, |other| self.in_group(other).len());
        let moves = |place: usize| match place {
            _ if (first..=last).contains(&place) && is_forward => place + count,
            _ if (first..=last).contains(&place) => place - count,
            _ if is_forward && (last + 1..=last + count).contains(&place) => {
                place - (last + 1 - first)
            }
            _ if !is_forward && (first - count..first).contains(&place) => {
                place + (last + 1 - first)
            }
            _ => place,
        };
        self.arrange(|place, _| moves(place));
    }

    /// Forgets groups without tabs, and opens the one that has the tab in front.
    fn look_at_groups(&mut self) {
        let tabs = &self.all;
        let front = tabs[self.front].group;
        self.groups
            .retain(|group| tabs.iter().any(|tab| tab.group == Some(group.number)));
        for group in &mut self.groups {
            group.is_folded &= front != Some(group.number);
        }
    }

    /// How many are pinned.
    fn pinned(&self) -> usize {
        self.all.iter().take_while(|tab| tab.is_pinned).count()
    }

    /// Pins a tab after the other pinned ones, or puts it before all that aren't.
    pub fn pin(&mut self, number: u64, is_pinned: bool) {
        if is_pinned {
            self.join(number, None);
        }
        if let Some(place) = self.place(number) {
            self.all[place].is_pinned = is_pinned;
            self.arrange(|_, tab| !tab.is_pinned);
        }
    }

    /// Puts a tab in another place. Those that are pinned stay before the others. Between two tabs of
    /// a group, it joins them. If none of its own group is beside it, it leaves that.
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
        let mut to = to.clamp(if from < pinned { 0 } else { pinned }, last);
        let own = self.all[from].group;
        let others: Vec<_> = self.all.iter().filter(|tab| tab.number != number).collect();
        let beside = |to: usize| [to.checked_sub(1), Some(to)].map(|at| others.get(at?).copied());
        // Nobody sees where it is in a folded group, so it goes past that.
        while let [Some(before), Some(after)] = beside(to)
            && before.group == after.group
            && before.group != own
            && self.is_hidden(before)
        {
            to = if to > from { to + 1 } else { to - 1 };
        }
        let [before, after] = beside(to).map(|tab| tab?.group);
        let is_alone = own.is_some_and(|own| self.in_group(own).len() == 1);
        let group = if before.is_some() && before == after {
            before
        } else if [before, after].contains(&own) || is_alone {
            own
        } else {
            None
        };
        self.all[from].group = group;
        self.put(from, to);
        self.look_at_groups();
    }

    /// Moves the tab at `from` to `to`.
    fn put(&mut self, from: usize, to: usize) {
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
        // It may be gone by now.
        let Some(place) = self.place(number) else {
            return vec![];
        };
        let start = if only_after { place } else { 0 };
        let all = self.all[start..].iter().filter(|tab| !tab.is_pinned);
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
        tab.group = self.all.get(place - 1).and_then(|before| before.group);
        self.all.insert(place, tab);
        if place <= self.front {
            self.front += 1;
        }
        self.last_number
    }

    /// Adds tabs that only load their address once the person looks at them. `front` is the place
    /// among them of the one to show, and the first `pinned` ones were pinned. Each one can have the
    /// place of its group in `groups`.
    pub fn restore(
        &mut self,
        addresses: impl Iterator<Item = (Url, Option<usize>)>,
        front: Option<usize>,
        pinned: usize,
        groups: &[Group],
    ) {
        let is_empty = |tab: &Tab<Page>| tab.page.is_none() && tab.opened.is_none();
        let mut before = self.all.len();
        let first_group = self.last_number + 1;
        for group in groups {
            self.last_number += 1;
            self.groups.push(Group {
                number: self.last_number,
                ..group.clone()
            });
        }
        for (place, (address, group)) in addresses.enumerate() {
            self.last_number += 1;
            let mut tab = Tab::new(self.last_number);
            tab.opened = Some(address);
            tab.is_pinned = place < pinned;
            tab.group = group.map(|group| first_group + group as u64);
            self.all.push(tab);
        }
        if self.all.len() == before {
            self.look_at_groups();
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
        self.look_at_groups();
    }

    pub fn show(&mut self, number: u64) {
        if let Some(place) = self.place(number) {
            self.front = place;
            self.look_at_groups();
        }
    }

    /// The places of the tabs that can be seen. There is always one, the one in front.
    fn seen(&self) -> Vec<usize> {
        let all = self.all.iter().enumerate();
        let seen = all.filter(|(place, tab)| *place == self.front || !self.is_hidden(tab));
        seen.map(|(place, _)| place).collect()
    }

    /// Shows the tab in this place, or the last one if there are fewer.
    pub fn show_place(&mut self, place: usize) {
        let seen = self.seen();
        self.front = seen[place.min(seen.len() - 1)];
    }

    /// Goes on by so many places, and around at the ends.
    pub fn step(&mut self, by: isize) {
        let seen = self.seen();
        let place = seen.partition_point(|place| *place < self.front) as isize;
        self.front = seen[(place + by).rem_euclid(seen.len() as isize) as usize];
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
            let is_seen = |place: &usize| !self.is_hidden(&self.all[*place]);
            let seen = (0..self.all.len()).filter(is_seen);
            if let Some(nearest) = seen.min_by_key(|place| place.abs_diff(self.front)) {
                self.front = nearest;
            }
            self.look_at_groups();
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
        let address = |it| (Url::parse(&format!("https://{it}.test/")).unwrap(), None);
        let addresses = || (1..=3).map(address);
        let mut tabs = Tabs::<()>::new();
        tabs.restore(std::iter::empty(), Some(0), 0, &[]);
        assert_eq!(numbers(&tabs), (vec![1], 1));
        // The empty tab makes room for them.
        tabs.restore(addresses(), Some(1), 0, &[]);
        assert_eq!(numbers(&tabs), (vec![2, 3, 4], 3));
        assert_eq!(tabs.front().opened, addresses().nth(1).map(|it| it.0));
        tabs.restore(addresses().take(1), Some(7), 0, &[]);
        assert_eq!(numbers(&tabs), (vec![2, 3, 4, 5], 5));
        tabs.restore(addresses().take(1), None, 0, &[]);
        assert_eq!(numbers(&tabs), (vec![2, 3, 4, 5, 6], 5));
        // Pinned ones come before those that the person has opened in the meantime.
        tabs.restore(addresses(), None, 2, &[]);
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
        assert!(tabs.others(99, false).is_empty());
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

    /// The numbers of the tabs, each with that of its group.
    fn grouped(tabs: &Tabs<()>) -> Vec<(u64, u64)> {
        let all = tabs.iter().map(|tab| (tab.number, tab.group.unwrap_or(0)));
        all.collect()
    }

    #[test]
    fn tabs_of_a_group_stay_together() {
        let mut tabs = Tabs::new();
        (0..4).for_each(|_| tabs.open());
        tabs.pin(1, true);
        assert_eq!(tabs.begin_group(3, 8), Some(6));
        tabs.join(5, Some(6));
        assert_eq!(grouped(&tabs), [(1, 0), (2, 0), (3, 6), (5, 6), (4, 0)]);
        // Between two of them, or beside its own, a tab is in the group.
        tabs.move_to(2, 2);
        assert_eq!(grouped(&tabs), [(1, 0), (3, 6), (2, 6), (5, 6), (4, 0)]);
        tabs.move_to(2, 3);
        assert_eq!(grouped(&tabs), [(1, 0), (3, 6), (5, 6), (2, 6), (4, 0)]);
        tabs.move_to(2, 4);
        assert_eq!(grouped(&tabs), [(1, 0), (3, 6), (5, 6), (4, 0), (2, 0)]);
        // New ones belong to the one beside them.
        tabs.show(3);
        tabs.open();
        assert_eq!(tabs.open_for(5, ()), 8);
        assert_eq!(tabs.in_group(6), [3, 7, 5, 8]);
        // The first one comes out before the others, and any other after them.
        tabs.join(7, None);
        tabs.join(3, None);
        let all = [(1, 0), (3, 0), (5, 6), (8, 6), (7, 0), (4, 0), (2, 0)];
        assert_eq!(grouped(&tabs), all);
        tabs.join(1, Some(6));
        assert!(!tabs.iter().any(|tab| tab.is_pinned));
        assert_eq!(tabs.in_group(6), [5, 8, 1]);
        tabs.pin(8, true);
        assert_eq!(tabs.in_group(6), [5, 1]);
        tabs.join(5, None);
        assert!(tabs.close(1));
        assert_eq!(tabs.groups(), []);
        // An old click finds nothing any more.
        assert_eq!(tabs.begin_group(1, 8), None);
        tabs.move_group(6, true);
    }

    #[test]
    fn groups_move_past_each_other() {
        let mut tabs = Tabs::new();
        (0..5).for_each(|_| tabs.open());
        tabs.pin(1, true);
        assert_eq!(tabs.begin_group(3, 2), Some(7));
        tabs.join(4, Some(7));
        assert_eq!(tabs.begin_group(5, 2), Some(8));
        tabs.join(6, Some(8));
        assert_eq!(tabs.groups().iter().map(|it| it.color).sum::<usize>(), 1);
        for (group, is_forward, expected) in [
            (7, false, vec![1, 3, 4, 2, 5, 6]),
            (7, false, vec![1, 3, 4, 2, 5, 6]),
            (7, true, vec![1, 2, 3, 4, 5, 6]),
            (7, true, vec![1, 2, 5, 6, 3, 4]),
            (7, true, vec![1, 2, 5, 6, 3, 4]),
            (7, false, vec![1, 2, 3, 4, 5, 6]),
        ] {
            tabs.move_group(group, is_forward);
            assert_eq!(numbers(&tabs), (expected, 6));
        }
        // Its only tab takes the group along.
        tabs.close(6);
        tabs.move_to(5, 1);
        assert_eq!(tabs.in_group(8), [5]);
        assert_eq!(numbers(&tabs).0, [1, 5, 2, 3, 4]);
        tabs.end_group(7);
        assert_eq!(tabs.groups().len(), 1);
    }

    #[test]
    fn a_folded_group_is_out_of_the_way() {
        let mut tabs = Tabs::new();
        (0..4).for_each(|_| tabs.open());
        let group = tabs.begin_group(2, 8).unwrap();
        tabs.join(3, Some(group));
        tabs.show(3);
        assert!(tabs.fold(group, true));
        assert_eq!(tabs.front().number, 4);
        tabs.step(-1);
        assert_eq!(tabs.front().number, 1);
        tabs.show_place(1);
        assert_eq!(tabs.front().number, 4);
        // Others go past it, and don't join.
        tabs.move_to(4, 2);
        assert_eq!(numbers(&tabs), (vec![1, 4, 2, 3, 5], 4));
        tabs.move_to(4, 2);
        assert_eq!(numbers(&tabs), (vec![1, 2, 3, 4, 5], 4));
        assert_eq!(tabs.in_group(group), [2, 3]);
        // It only opens if nothing else is left.
        assert!(tabs.close(1) && tabs.close(4));
        assert_eq!(tabs.front().number, 5);
        assert!(tabs.close(5));
        assert!(!tabs.groups()[0].is_folded);
        assert!(!tabs.fold(group, true));
    }

    #[test]
    fn groups_come_back_with_their_tabs() {
        let address = |(place, group)| {
            let address = Url::parse(&format!("https://{place}.test/")).unwrap();
            (address, group)
        };
        let group = |name: &str| Group {
            name: name.into(),
            is_folded: true,
            ..Group::default()
        };
        let all = [(1, None), (2, Some(1)), (3, Some(1)), (4, Some(0))];
        let mut tabs = Tabs::<()>::new();
        let groups = [group("a"), group("b"), group("gone")];
        tabs.restore(all.into_iter().map(address), Some(3), 0, &groups);
        let all = tabs.groups().iter();
        let all: Vec<_> = all.map(|it| (&*it.name, it.is_folded)).collect();
        assert_eq!(all, [("a", false), ("b", true)]);
        assert_eq!(tabs.in_group(tabs.groups()[1].number).len(), 2);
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
