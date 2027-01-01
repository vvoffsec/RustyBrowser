//! The pages that the person was on, and those that they marked.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::{Position, Url};

use crate::keep::{Keeper, Name};
use crate::policy;
use crate::shown_text::Address;

const DAY: u64 = 24 * 60 * 60;
const YEAR: u64 = 365 * DAY;
/// How long the browser remembers a page after the last visit, in seconds.
const LONGEST: u64 = 90 * DAY;
/// How many pages it remembers or takes from another browser, and how many of them from one site. A
/// page can give itself any number of addresses, and mustn't push out all others.
pub const MOST: usize = 20_000;
const MOST_OF_ONE: usize = 2_000;
/// In letters.
pub const LONGEST_ADDRESS: usize = 2_000;
pub const LONGEST_TITLE: usize = 200;
/// After so many pieces, the file is written anew, without what was replaced since then.
const MOST_PIECES: usize = 1_000;
/// The same for what the pieces after the first one have together.
const MOST_BYTES: usize = 32 * 1024 * 1024;
/// Whoever comes back to a page before that has never left it, in seconds. A page can change its address
/// each time that the person does something.
const SHORTEST: u64 = 30 * 60;
/// How many pages of one site are suggested, apart from those that the person has chosen before.
const SUGGESTED_OF_ONE: usize = 3;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub address: String,
    pub title: String,
    /// When it was visited or marked last, in seconds since 1970.
    pub time: u64,
    /// Only those that the person caused. A bookmark has none if it came from a file, and the person
    /// hasn't changed it since then.
    pub visits: u32,
    /// The person has typed the address, or picked it from a list.
    pub is_typed: bool,
}

/// Who a new address of a tab comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Cause {
    /// The page itself, as far as the browser knows. It can change its address as often as it wants.
    #[default]
    Page,
    /// The person has clicked or pressed something. That counts for one address.
    Person,
    /// The person has typed the address, or picked it from a list.
    Address,
}

impl Place {
    /// A bookmark from a file, if there can be one for this address.
    pub fn imported(address: &Url, title: &str, time: u64) -> Option<Self> {
        Some(Self {
            address: whole(address)?,
            title: title.chars().take(LONGEST_TITLE).collect(),
            time,
            visits: 0,
            is_typed: false,
        })
    }

    /// How likely the person wants to go there again. A day-old visit counts more than several from
    /// last month.
    fn weight(&self, now: u64) -> u64 {
        let weight = match now.saturating_sub(self.time) / DAY {
            0..4 => 100,
            4..14 => 70,
            14..31 => 50,
            _ => 10,
        };
        weight * u64::from(self.visits.clamp(1, 100))
    }

    /// Without the parts that are the same for most.
    fn short(&self) -> &str {
        let rest = self.address.split_once("://").map_or("", |(_, rest)| rest);
        rest.strip_prefix("www.").unwrap_or(rest)
    }

    fn server(&self) -> &str {
        self.short().split(['/', '?', '#']).next().unwrap_or("")
    }

    fn site(&self) -> String {
        site(&self.address)
    }

    fn has(&self, words: &[String]) -> bool {
        has(&self.address, &self.title, words)
    }
}

/// Whether all of these [`words`] are in the address or the title.
pub fn has(address: &str, title: &str, words: &[String]) -> bool {
    let (address, title) = (address.to_lowercase(), title.to_lowercase());
    let is_there = |word: &String| address.contains(&**word) || title.contains(&**word);
    words.iter().all(is_there)
}

pub struct Places {
    name: Name,
    all: HashMap<String, Place>,
    /// The addresses of those that aren't written yet.
    changed: BTreeSet<String>,
    /// Something is gone, and mustn't stay in the file.
    has_less: bool,
    /// How many pieces the file has, and how many bytes there are after the first.
    pieces: usize,
    added: usize,
    /// What the person has removed before the file was read. It mustn't come back from there.
    gone: BTreeSet<String>,
    gone_since: Option<u64>,
    is_loaded: bool,
    /// Another one when an open list has to change. The pages that the person visits in the meantime
    /// don't count, because the list would move while they point at it.
    pub version: u64,
}

impl Places {
    pub fn new(name: Name) -> Self {
        Self {
            name,
            all: HashMap::new(),
            changed: BTreeSet::new(),
            has_less: false,
            pieces: 0,
            added: 0,
            gone: BTreeSet::new(),
            gone_since: None,
            is_loaded: false,
            version: 0,
        }
    }

    pub fn sites(&self) -> BTreeSet<String> {
        self.all.values().map(Place::site).collect()
    }

    /// Forgets what is new since the start, because it shouldn't have been kept.
    pub fn drop_new(&mut self) {
        self.all.clear();
        self.changed.clear();
        self.version += 1;
    }

    /// Takes in what was in the file. The person can already have been on some pages by then.
    pub fn load(&mut self, pieces: &[Vec<u8>], now: u64) {
        let mut old = HashMap::new();
        for piece in pieces {
            for place in postcard::from_bytes::<Vec<Place>>(piece).unwrap_or_default() {
                old.insert(place.address.clone(), place);
            }
        }
        let count = old.len();
        let gone = std::mem::take(&mut self.gone);
        let gone_since = self.gone_since.take().unwrap_or(u64::MAX);
        old.retain(|address, place| place.time < gone_since && !gone.contains(address));
        self.has_less |= old.len() < count;
        self.is_loaded = true;
        for (address, place) in old {
            let (visits, is_typed) = (place.visits, place.is_typed);
            let newer = self.all.entry(address).or_insert(place);
            if newer.time > now {
                // The clock was wrong.
                newer.time = now;
            }
            if self.changed.contains(&newer.address) {
                newer.visits = newer.visits.saturating_add(visits);
                newer.is_typed |= is_typed;
            }
        }
        self.pieces = pieces.len();
        self.added = pieces.iter().skip(1).map(Vec::len).sum();
        self.version += 1;
        self.trim(now);
    }

    /// The person is on this page now.
    pub fn visit(&mut self, address: &Url, title: &str, now: u64, cause: Cause) {
        let Some(address) = to_keep(address) else {
            return;
        };
        let place = self.all.entry(address.clone()).or_default();
        if cause != Cause::Page && (place.visits == 0 || now.saturating_sub(place.time) >= SHORTEST)
        {
            place.visits = place.visits.saturating_add(1);
        }
        place.is_typed |= cause == Cause::Address;
        place.time = now;
        // The next one of the page comes later.
        if !title.is_empty() || place.title.is_empty() {
            place.title = title.chars().take(LONGEST_TITLE).collect();
        }
        place.address = address.clone();
        self.changed.insert(address);
        if self.name == Name::Bookmarks {
            self.version += 1;
        }
        // Nothing else does it where the files can't be written.
        if self.all.len() > MOST + MOST_OF_ONE {
            self.trim(now);
        }
    }

    /// Adds a bookmark from elsewhere, and returns whether it's new. One that is here already stays as
    /// it is.
    pub fn add(&mut self, place: Place) -> bool {
        // Finding one among more takes too long while the person types.
        if self.is_full() || self.has_kept(&place.address) {
            return false;
        }
        self.changed.insert(place.address.clone());
        self.all.insert(place.address.clone(), place);
        self.version += 1;
        true
    }

    /// The person calls it like this from now on. The page has no say in that. It's their own bookmark
    /// then, also if it came from a file.
    pub fn rename(&mut self, address: &str, title: &str) {
        let title: String = title.trim().chars().take(LONGEST_TITLE).collect();
        let place = self.all.get_mut(address);
        if let Some(place) = place.filter(|place| place.title != title || place.visits == 0) {
            place.title = title;
            place.visits = place.visits.max(1);
            self.changed.insert(address.into());
            self.version += 1;
        }
    }

    /// Whether some of these bookmarks came from a file.
    pub fn has_imported(&self) -> bool {
        self.all.values().any(|place| place.visits == 0)
    }

    /// Removes the bookmarks that came from a file, and returns how many there were.
    pub fn remove_imported(&mut self) -> usize {
        let count = self.all.len();
        self.keep_only(|place| place.visits > 0);
        self.version += 1;
        count - self.all.len()
    }

    /// Whether there is no room for other bookmarks from elsewhere.
    pub fn is_full(&self) -> bool {
        self.all.len() >= MOST
    }

    /// The page has a new title.
    pub fn call(&mut self, address: &Url, title: &str) {
        let place = to_keep(address).and_then(|address| self.all.get_mut(&address));
        let title: String = title.chars().take(LONGEST_TITLE).collect();
        if let Some(place) = place.filter(|place| place.title != title && !title.is_empty()) {
            place.title = title;
            self.changed.insert(place.address.clone());
        }
    }

    pub fn has(&self, address: &Url) -> bool {
        to_keep(address).is_some_and(|address| self.has_kept(&address))
    }

    /// The same for an address as it's kept.
    pub fn has_kept(&self, address: &str) -> bool {
        self.all.contains_key(address)
    }

    pub fn get(&self, address: &str) -> Option<&Place> {
        self.all.get(address)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Place> {
        self.all.values()
    }

    pub fn remove(&mut self, address: &str) {
        self.keep_only(|place| place.address != address);
        if !self.is_loaded {
            self.gone.insert(address.into());
        }
        self.version += 1;
    }

    /// Forgets all pages where the person was at or after this time. What they did before that on the
    /// same page is gone too.
    pub fn forget_since(&mut self, time: u64) {
        self.keep_only(|place| place.time < time);
        if !self.is_loaded {
            self.gone_since = Some(self.gone_since.unwrap_or(time).min(time));
        }
        self.version += 1;
    }

    fn keep_only(&mut self, is_kept: impl Fn(&Place) -> bool) {
        let count = self.all.len();
        self.all.retain(|_, place| is_kept(place));
        if self.all.len() < count {
            self.has_less = true;
        }
    }

    fn trim(&mut self, now: u64) {
        if self.name != Name::History {
            return;
        }
        self.keep_only(|place| now.saturating_sub(place.time) < LONGEST);
        if self.all.len() <= MOST_OF_ONE {
            return;
        }
        let mut newest: Vec<_> = self.all.values().collect();
        // Those that the person never went to go first.
        newest.sort_unstable_by_key(|place| std::cmp::Reverse((place.visits > 0, place.time)));
        // Finding out the site takes long.
        let mut sites = HashMap::new();
        let mut counts = HashMap::new();
        let mut left = MOST;
        let mut extra = BTreeSet::new();
        for place in newest {
            let site = sites.entry(place.server()).or_insert_with(|| place.site());
            let count: &mut usize = counts.entry(site.clone()).or_default();
            *count += 1;
            if *count > MOST_OF_ONE || left == 0 {
                extra.insert(place.address.clone());
            } else {
                left -= 1;
            }
        }
        // The file can still have these until it's written anew. Otherwise a page could make the
        // browser do that all the time.
        self.all.retain(|address, _| !extra.contains(address));
    }

    /// Writes what is new, and everything if the file lacks something.
    pub fn write(&mut self, keeper: &Keeper, now: u64, lacks: bool) {
        self.has_less |= lacks;
        if self.changed.is_empty() && !self.has_less {
            return;
        }
        self.trim(now);
        let changed = std::mem::take(&mut self.changed);
        let is_long = self.pieces >= MOST_PIECES || self.added >= MOST_BYTES;
        if std::mem::take(&mut self.has_less) || is_long {
            keeper.replace(self.name, encode(self.all.values()));
            self.pieces = 1;
            self.added = 0;
        } else {
            let changed = changed.iter().filter_map(|address| self.all.get(address));
            let piece = encode(changed);
            self.added += piece.len();
            self.pieces += 1;
            keeper.add(self.name, piece);
        }
    }

    /// The first page of the website that this one is from, with its title if it's known.
    fn first_page(&self, place: &Place) -> Option<Place> {
        let address = String::from(Url::parse(&place.address).ok()?.join("/").ok()?);
        let known = self.all.get(&address).cloned();
        Some(known.unwrap_or(Place {
            address,
            ..Place::default()
        }))
    }

    /// Those with all of these words, the last one first.
    pub fn list(&self, text: &str) -> Vec<&Place> {
        let words = words(text);
        let mut found: Vec<_> = self.all.values().filter(|it| it.has(&words)).collect();
        found.sort_unstable_by(|one, other| {
            (other.time, &one.address).cmp(&(one.time, &other.address))
        });
        found
    }
}

/// Whoever has a site can make up any number of servers in it, and use all of their ports.
pub fn site(address: &str) -> String {
    let Ok(mut url) = Url::parse(address) else {
        return String::new();
    };
    // An address without a server has none.
    let _ = url.set_port(None);
    Address::of(&url).site
}

/// The websites that the person opens most. Those in `without` are left out. Which page of one it is
/// matters, because a link on any website could have led there. So it's one whose address the person has
/// typed or picked, or else the first page of the website.
pub fn most_visited(
    history: &Places,
    without: &BTreeSet<String>,
    most: usize,
    now: u64,
) -> Vec<Place> {
    /// The rest can't change much, and it takes a while to find out which site each one is from.
    const LOOKED_AT: usize = 500;
    // Those with the same weight need a fixed order.
    let order = |place: &&Place| (Reverse(place.weight(now)), place.address.len());
    let mut servers = HashMap::<&str, (&Place, Option<&Place>)>::new();
    let is_site = |place: &&Place| place.visits > 0 && place.address.starts_with("http");
    for place in history.all.values().filter(is_site) {
        let comes_first =
            |other: &Place| (order(&place), &place.address) < (order(&other), &other.address);
        // One page can have any number of addresses, so they don't add up.
        let (first, chosen) = servers.entry(place.server()).or_insert((place, None));
        if comes_first(first) {
            *first = place;
        }
        // What the person has searched for has a question mark.
        let is_chosen = place.is_typed && !place.address.contains('?');
        if is_chosen && chosen.is_none_or(comes_first) {
            *chosen = Some(place);
        }
    }
    let mut servers: Vec<_> = servers.into_values().collect();
    servers.sort_unstable_by_key(|(first, _)| (order(first), &first.address));
    let mut sites = without.clone();
    let servers = servers.into_iter().take(LOOKED_AT);
    let new = servers.filter(|(first, _)| sites.insert(first.site()));
    new.filter_map(|(first, chosen)| chosen.cloned().or_else(|| history.first_page(first)))
        .take(most)
        .collect()
}

/// What the person may want to open when they've typed this, and whether it's marked.
pub fn suggest(
    history: &Places,
    bookmarks: &Places,
    text: &str,
    most: usize,
    now: u64,
) -> Vec<(Place, bool)> {
    let words = words(text);
    if words.is_empty() {
        return Vec::new();
    }
    let start = text.trim().to_lowercase();
    let start = start.split_once("://").map_or(&*start, |(_, rest)| rest);
    let start = start.strip_prefix("www.").unwrap_or(start);
    let mut found: Vec<_> = (history.all.values())
        .chain(
            bookmarks
                .all
                .values()
                .filter(|it| !history.all.contains_key(&it.address)),
        )
        .filter(|place| place.has(&words))
        .map(|place| {
            let mark = bookmarks.get(&place.address);
            let weight = place.weight(now);
            // A page can't get here by itself, no matter what it calls itself. Whoever wrote a file
            // with bookmarks has chosen those, and not the person.
            let is_chosen = place.is_typed || mark.is_some_and(|mark| mark.visits > 0);
            // Whoever types the start of an address mostly wants that one, and the shortest first.
            let begins = !start.is_empty() && place.short().to_lowercase().starts_with(start);
            ((is_chosen, begins, weight), place, mark.is_some())
        })
        .collect();
    found.sort_unstable_by(|(one, first, _), (other, second, _)| {
        (other, first.address.len(), &first.address).cmp(&(
            one,
            second.address.len(),
            &second.address,
        ))
    });
    let mut counts = HashMap::new();
    let found = found.into_iter().filter(|((is_chosen, ..), place, _)| {
        *is_chosen || {
            let count: &mut usize = counts.entry(place.site()).or_default();
            *count += 1;
            *count <= SUGGESTED_OF_ONE
        }
    });
    found
        .take(most)
        .map(|(_, place, is_marked)| (place.clone(), is_marked))
        .collect()
}

pub fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_lowercase).collect()
}

fn encode<'a>(places: impl Iterator<Item = &'a Place>) -> Vec<u8> {
    let places: Vec<_> = places.collect();
    postcard::to_allocvec(&places).expect("this can always be written")
}

/// The address as it's kept, if it's one to go back to. Others, such as `data:`, are the page itself.
/// A page mustn't stay out of the history by having a long address, so only its start counts then.
pub fn to_keep(address: &Url) -> Option<String> {
    whole(address)
        .or_else(|| up_to(address, Position::AfterPath))
        .or_else(|| up_to(&address.join("/").ok()?, Position::AfterPath))
}

/// The address as it's kept, but nothing if that's only its start. A bookmark would lead elsewhere.
pub fn whole(address: &Url) -> Option<String> {
    up_to(address, Position::AfterFragment)
}

fn up_to(address: &Url, end: Position) -> Option<String> {
    if !matches!(address.scheme(), "http" | "https" | "file") || !policy::may_open(address) {
        return None;
    }
    // Names and passwords don't belong in here.
    let before = &address[..Position::BeforeUsername];
    let kept = format!("{before}{}", &address[Position::BeforeHost..end]);
    (kept.len() <= LONGEST_ADDRESS).then_some(kept)
}

pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// How long ago something was, in words.
pub fn ago(time: u64, now: u64) -> String {
    let (count, unit) = match now.saturating_sub(time) {
        0..60 => return "Just now".into(),
        seconds @ 60..3600 => (seconds / 60, "minute"),
        seconds @ 3600..DAY => (seconds / 3600, "hour"),
        seconds @ DAY..YEAR => (seconds / DAY, "day"),
        // Bookmarks can be old.
        seconds => (seconds / YEAR, "year"),
    };
    let more = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{more} ago")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000 * DAY;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn history(pages: &[(&str, &str, u64)]) -> Places {
        let mut history = Places::new(Name::History);
        for (address, title, days) in pages {
            history.visit(&url(address), title, NOW - days * DAY, Cause::Person);
        }
        history
    }

    fn addresses(places: Vec<&Place>) -> Vec<&str> {
        places.into_iter().map(|it| &*it.address).collect()
    }

    #[test]
    fn each_website_counts_once_at_the_start() {
        const NOW: u64 = 100 * DAY;
        let mut history = Places::new(Name::History);
        let mut visit = |address: &str, times: u64, day: u64, cause| {
            for time in (1..=times).rev() {
                let time = (100 - day) * DAY - time * 2 * SHORTEST;
                history.visit(&url(address), "A title", time, cause);
            }
        };
        visit("https://news.example/", 5, 1, Cause::Person);
        visit("https://news.example/one", 1, 1, Cause::Person);
        visit("https://shop.example/basket", 4, 1, Cause::Address);
        visit("https://shop.example/basket?of=other", 6, 1, Cause::Person);
        visit("https://old.example/", 20, 60, Cause::Person);
        visit("https://gone.example/", 9, 1, Cause::Person);
        visit("file:///home/list.html", 9, 1, Cause::Person);
        visit("https://alone.example/", 9, 1, Cause::Page);
        // Another website has led there.
        visit(
            "https://bank.example:444/give?to=other",
            3,
            1,
            Cause::Person,
        );
        // They are all from one visit.
        for number in 0..600 {
            let address = format!("https://a.example/{number}");
            visit(&address, 1, 0, Cause::Person);
        }
        visit("https://find.example/?q=secret", 1, 5, Cause::Address);
        let without = ["gone.example".to_owned()].into();
        let of = |most| {
            let found = most_visited(&history, &without, most, NOW);
            let found = found.into_iter().map(|it| (it.address, it.title));
            found.collect::<Vec<_>>()
        };
        let all = [
            ("https://shop.example/basket", "A title"),
            ("https://news.example/", "A title"),
            ("https://bank.example:444/", ""),
            ("https://old.example/", "A title"),
            ("https://a.example/", ""),
            ("https://find.example/", ""),
        ];
        let all = all.map(|(address, title)| (address.to_owned(), title.to_owned()));
        assert_eq!(of(8), all);
        assert_eq!(of(2), all[..2]);
    }

    #[test]
    fn bookmarks_from_elsewhere_change_none_that_are_here() {
        let mut bookmarks = Places::new(Name::Bookmarks);
        bookmarks.load(&[], NOW);
        bookmarks.visit(&url("https://a.example"), "Own", NOW, Cause::Person);
        let marked = |address: &str, time| Place::imported(&url(address), "New", time);
        let new = [
            "https://a.example",
            "https://b.example",
            "https://b.example",
        ];
        let new = new.map(|address| marked(address, 5).unwrap());
        let version = bookmarks.version;
        assert_eq!(new.map(|place| bookmarks.add(place)), [false, true, false]);
        assert_ne!(bookmarks.version, version);
        let titles: Vec<_> = bookmarks.list("").iter().map(|it| &*it.title).collect();
        assert_eq!(titles, ["Own", "New"]);
        assert!(bookmarks.changed.contains("https://b.example/"));
        assert_eq!(marked("javascript:a", 5), None);

        let many = (0..=MOST).map(|number| marked(&format!("https://c.example/{number}"), 5));
        assert!(!bookmarks.is_full());
        let added = many.filter(|place| bookmarks.add(place.clone().unwrap()));
        assert_eq!(added.count(), MOST - 2);
        assert!(bookmarks.is_full());

        let version = bookmarks.version;
        bookmarks.rename("https://a.example/", "Own ");
        assert_eq!(bookmarks.version, version);
        bookmarks.rename("https://b.example/", "New ");
        assert_ne!(bookmarks.version, version);
        bookmarks.rename("https://b.example/", "Newer");
        assert_eq!(bookmarks.get("https://b.example/").unwrap().title, "Newer");

        // What the person has marked or changed isn't from the file any more.
        assert!(bookmarks.has_imported());
        assert_eq!(bookmarks.remove_imported(), MOST - 2);
        assert!(!bookmarks.has_imported() && !bookmarks.is_full() && bookmarks.has_less);
        assert_eq!(bookmarks.list("").len(), 2);
    }

    #[test]
    fn pages_are_found_by_their_words() {
        let history = history(&[
            ("https://news.test/", "The news", 2),
            ("https://me:secret@shop.test/shoes?size=40", "Red shoes", 1),
            ("data:text/html,shoes", "shoes", 0),
        ]);
        assert_eq!(
            addresses(history.list("")),
            ["https://shop.test/shoes?size=40", "https://news.test/"]
        );
        assert_eq!(addresses(history.list("TEST red")).len(), 1);
        assert!(history.list("red news").is_empty());
    }

    #[test]
    fn a_long_address_is_kept_without_its_end() {
        let long = "a".repeat(LONGEST_ADDRESS);
        for (address, kept) in [
            (
                format!("https://me@one.test/b?{long}#c"),
                "https://one.test/b",
            ),
            (format!("https://one.test/b#{long}"), "https://one.test/b"),
            (
                format!("https://one.test:81/{long}?b"),
                "https://one.test:81/",
            ),
            (format!("file:///b?{long}"), "file:///b"),
            (format!("file:///{long}"), "file:///"),
        ] {
            assert_eq!(to_keep(&url(&address)).as_deref(), Some(kept));
            assert_eq!(whole(&url(&address)), None);
        }
    }

    #[test]
    fn the_likeliest_page_comes_first() {
        let mut history = history(&[
            ("https://www.weather.test/today", "Today", 1),
            ("https://www.weather.test/", "Weather", 30),
            ("https://blog.test/", "About the weather", 1),
            ("https://blog.test/", "About the weather", 0),
        ]);
        let mut bookmarks = Places::new(Name::Bookmarks);
        let marked = url("https://wea.test/");
        bookmarks.visit(&marked, "Marked", NOW - 80 * DAY, Cause::Person);
        let suggest = |history: &Places, text| {
            let found = suggest(history, &bookmarks, text, 3, NOW);
            found
                .into_iter()
                .map(|(it, is_marked)| (it.address, is_marked))
                .collect::<Vec<_>>()
        };
        let expected = [
            ("https://wea.test/", true),
            ("https://www.weather.test/today", false),
            ("https://www.weather.test/", false),
        ];
        let expected = expected.map(|(address, is_marked)| (address.to_owned(), is_marked));
        assert_eq!(suggest(&history, "wea"), expected);
        assert_eq!(suggest(&history, "https://www.wea"), expected[1..]);
        assert!(suggest(&history, " ").is_empty());
        history.remove("https://www.weather.test/today");
        assert_eq!(suggest(&history, "today"), []);
    }

    /// Whoever writes a file with bookmarks can guess the bank.
    #[test]
    fn bookmarks_from_a_file_come_after_those_that_the_person_chose() {
        let mut history = history(&[]);
        let bank = "https://online.mybank.test/";
        history.visit(&url(bank), "My Bank", NOW - 40 * DAY, Cause::Address);
        let mut bookmarks = Places::new(Name::Bookmarks);
        for number in 0..6 {
            let address = url(&format!("https://mybank.test.a{number}.evil.test/"));
            bookmarks.add(Place::imported(&address, "My Bank", NOW).unwrap());
        }
        let found = |history: &Places, bookmarks: &Places| {
            let found = suggest(history, bookmarks, "mybank", 6, NOW).into_iter();
            found.map(|(it, _)| it.address).collect::<Vec<_>>()
        };
        let suggested = found(&history, &bookmarks);
        assert_eq!(suggested[0], bank);
        assert_eq!(suggested.len(), 1 + SUGGESTED_OF_ONE);
        // Once the person has opened or changed one, it's theirs.
        let own = "https://mybank.test.a3.evil.test/";
        history.visit(&url(own), "My Bank", NOW, Cause::Address);
        assert_eq!(found(&history, &bookmarks)[0], own);
        history.remove(own);
        bookmarks.rename(own, "My Bank");
        assert_eq!(found(&history, &bookmarks)[0], own);
    }

    #[test]
    fn old_pages_and_too_many_of_one_site_go() {
        let mut history = history(&[
            ("https://old.test/", "", 91),
            ("https://good.test/", "", 80),
        ]);
        for number in 0..MOST_OF_ONE + 10 {
            let server = number % 7;
            let address = format!("https://a{server}.many.test:{}/{number}", 1000 + server);
            history.visit(&url(&address), "", NOW, Cause::Page);
        }
        history.trim(NOW);
        assert!(history.has_less);
        history.has_less = false;
        history.visit(&url("https://many.test/new"), "", NOW, Cause::Person);
        history.trim(NOW);
        assert!(!history.has_less && history.has(&url("https://many.test/new")));
        assert_eq!(history.all.len(), MOST_OF_ONE + 1);
        assert!(history.has(&url("https://good.test/")));

        let mut bookmarks = Places::new(Name::Bookmarks);
        bookmarks.visit(&url("https://old.test/"), "", 0, Cause::Person);
        bookmarks.trim(NOW);
        assert_eq!(bookmarks.all.len(), 1);
    }

    #[test]
    fn what_was_kept_and_what_is_new_come_together() {
        let old = history(&[
            ("https://one.test/", "One", 3),
            ("https://two.test/", "Two", 2),
        ]);
        let pieces = [
            encode(old.all.values()),
            encode(
                [Place {
                    title: "Newer".into(),
                    ..old.all["https://two.test/"].clone()
                }]
                .iter(),
            ),
            b"damaged".to_vec(),
        ];
        let mut places = history(&[("https://one.test/", "One now", 0)]);
        places.load(&pieces, NOW);
        let titles: Vec<_> = places
            .list("")
            .iter()
            .map(|it| (&*it.title, it.visits))
            .collect();
        assert_eq!(titles, [("One now", 2), ("Newer", 1)]);
        places.forget_since(NOW - DAY);
        assert_eq!(addresses(places.list("")), ["https://two.test/"]);
        assert!(places.has_less);
    }

    #[test]
    fn what_is_forgotten_early_does_not_come_back() {
        let old = history(&[
            ("https://one.test/", "", 3),
            ("https://two.test/", "", 2),
            ("https://three.test/", "", 0),
        ]);
        let mut places = history(&[("https://two.test/", "", 0)]);
        places.remove("https://two.test/");
        places.forget_since(NOW - DAY);
        places.visit(&url("https://four.test/"), "", NOW, Cause::Person);
        places.load(&[encode(old.all.values())], NOW);
        assert_eq!(
            addresses(places.list("")),
            ["https://four.test/", "https://one.test/"]
        );
        assert!(places.has_less);
    }

    #[test]
    fn pages_from_before_the_settings_can_go() {
        let old = history(&[("https://one.test/", "", 2), ("https://two.test/", "", 1)]);
        let mut places = history(&[("https://two.test/", "", 0)]);
        places.remove("https://two.test/");
        places.visit(&url("https://three.test/"), "", NOW, Cause::Person);
        places.drop_new();
        places.load(&[encode(old.all.values())], NOW);
        assert_eq!(addresses(places.list("")), ["https://one.test/"]);
        assert!(places.changed.is_empty());
    }

    #[test]
    fn a_page_cannot_make_itself_likelier() {
        let mut history = Places::new(Name::History);
        let version = history.version;
        for (second, cause) in (0..200).zip([Cause::Person, Cause::Page].into_iter().cycle()) {
            for address in ["https://one.test/a", "https://one.test/b"] {
                history.visit(&url(address), "", NOW + second, cause);
            }
        }
        assert!(history.all.values().all(|place| place.visits == 1));
        let later = NOW + 199 + SHORTEST;
        history.visit(&url("https://one.test/a"), "", later, Cause::Page);
        assert_eq!(history.all["https://one.test/a"].visits, 1);
        history.visit(
            &url("https://one.test/a"),
            "",
            later + SHORTEST,
            Cause::Person,
        );
        assert_eq!(history.all["https://one.test/a"].visits, 2);
        // An open list stays as it is.
        assert_eq!(history.version, version);
        history.remove("https://one.test/a");
        assert_ne!(history.version, version);
    }

    #[test]
    fn a_page_cannot_push_what_the_person_chose_out_of_the_list() {
        let mut history = Places::new(Name::History);
        let typed = url("https://bank.test/");
        history.visit(&typed, "", NOW - 20 * DAY, Cause::Address);
        for number in 0..10 * SHORTEST {
            let address = format!("https://bank.test.evil.test/{}", number % 7);
            history.visit(&url(&address), "Bank", NOW + number, Cause::Person);
        }
        let other = url("https://other.test/");
        history.visit(&other, "About the bank", NOW, Cause::Person);
        let found = suggest(&history, &Places::new(Name::Bookmarks), "bank", 6, NOW);
        let found: Vec<_> = found.iter().map(|(place, _)| &*place.address).collect();
        assert_eq!(found[0], typed.as_str());
        assert_eq!(found.len(), 2 + SUGGESTED_OF_ONE);
        assert_eq!(found[4], other.as_str());
    }

    #[test]
    fn times_are_said_in_words() {
        let ago = |seconds| ago(NOW - seconds, NOW);
        assert_eq!(ago(59), "Just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(2 * 3600), "2 hours ago");
        assert_eq!(ago(3 * DAY), "3 days ago");
        assert_eq!(ago(800 * DAY), "2 years ago");
    }
}
