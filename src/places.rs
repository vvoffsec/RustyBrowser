//! The pages that the person was on, and those that they marked.

use std::collections::{BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::{Position, Url};

use crate::keep::{Keeper, Name};

const DAY: u64 = 24 * 60 * 60;
/// How long the browser remembers a page after the last visit, in seconds.
const LONGEST: u64 = 90 * DAY;
/// How many pages it remembers, and how many of them from one server. A page can give itself any
/// number of addresses, and mustn't push out all others.
const MOST: usize = 20_000;
const MOST_OF_ONE: usize = 2_000;
/// In letters.
const LONGEST_ADDRESS: usize = 2_000;
const LONGEST_TITLE: usize = 200;
/// After so many pieces, the file is written anew, without what was replaced since then.
const MOST_PIECES: usize = 1_000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub address: String,
    pub title: String,
    /// When it was visited or marked last, in seconds since 1970.
    pub time: u64,
    pub visits: u32,
}

impl Place {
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

    fn has(&self, words: &[String]) -> bool {
        let (address, title) = (self.address.to_lowercase(), self.title.to_lowercase());
        let is_there = |word: &String| address.contains(&**word) || title.contains(&**word);
        words.iter().all(is_there)
    }
}

pub struct Places {
    name: Name,
    all: HashMap<String, Place>,
    /// The addresses of those that aren't written yet.
    changed: BTreeSet<String>,
    /// Something is gone, and mustn't stay in the file.
    has_less: bool,
    /// How many pieces the file has.
    pieces: usize,
    /// Another one after each change.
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
            version: 0,
        }
    }

    /// Takes in what was in the file. The person can already have been on some pages by then.
    pub fn load(&mut self, pieces: &[Vec<u8>], now: u64) {
        let mut old = HashMap::new();
        for piece in pieces {
            for place in postcard::from_bytes::<Vec<Place>>(piece).unwrap_or_default() {
                old.insert(place.address.clone(), place);
            }
        }
        for (address, place) in old {
            let visits = place.visits;
            let newer = self.all.entry(address).or_insert(place);
            if newer.time > now {
                // The clock was wrong.
                newer.time = now;
            }
            if self.changed.contains(&newer.address) {
                newer.visits = newer.visits.saturating_add(visits);
            }
        }
        self.pieces = pieces.len();
        self.version += 1;
        self.trim(now);
    }

    /// The person is on this page now.
    pub fn visit(&mut self, address: &Url, title: &str, now: u64) {
        let Some(address) = to_keep(address) else {
            return;
        };
        let place = self.all.entry(address.clone()).or_default();
        place.visits = place.visits.saturating_add(1);
        place.time = now;
        // The next one of the page comes later.
        if !title.is_empty() || place.title.is_empty() {
            place.title = title.chars().take(LONGEST_TITLE).collect();
        }
        place.address = address.clone();
        self.changed.insert(address);
        self.version += 1;
        // Nothing else does it where the files can't be written.
        if self.all.len() > MOST + MOST_OF_ONE {
            self.trim(now);
        }
    }

    /// The page has a new title.
    pub fn call(&mut self, address: &Url, title: &str) {
        let place = to_keep(address).and_then(|address| self.all.get_mut(&address));
        let title: String = title.chars().take(LONGEST_TITLE).collect();
        if let Some(place) = place.filter(|place| place.title != title && !title.is_empty()) {
            place.title = title;
            self.changed.insert(place.address.clone());
            self.version += 1;
        }
    }

    pub fn has(&self, address: &Url) -> bool {
        to_keep(address).is_some_and(|address| self.all.contains_key(&address))
    }

    pub fn remove(&mut self, address: &str) {
        self.keep_only(|place| place.address != address);
    }

    pub fn remove_url(&mut self, address: &Url) {
        if let Some(address) = to_keep(address) {
            self.remove(&address);
        }
    }

    /// Forgets all pages where the person was at or after this time. What they did before that on the
    /// same page is gone too.
    pub fn forget_since(&mut self, time: u64) {
        self.keep_only(|place| place.time < time);
    }

    fn keep_only(&mut self, is_kept: impl Fn(&Place) -> bool) {
        let count = self.all.len();
        self.all.retain(|_, place| is_kept(place));
        if self.all.len() < count {
            self.has_less = true;
            self.version += 1;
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
        newest.sort_unstable_by_key(|place| std::cmp::Reverse(place.time));
        let mut counts = HashMap::new();
        let mut left = MOST;
        let mut extra = BTreeSet::new();
        for place in newest {
            let count: &mut usize = counts.entry(place.server()).or_default();
            *count += 1;
            if *count > MOST_OF_ONE || left == 0 {
                extra.insert(place.address.clone());
            } else {
                left -= 1;
            }
        }
        self.keep_only(|place| !extra.contains(&place.address));
    }

    /// Writes what is new.
    pub fn write(&mut self, keeper: &Keeper, now: u64) {
        if self.changed.is_empty() && !self.has_less {
            return;
        }
        self.trim(now);
        let changed = std::mem::take(&mut self.changed);
        if std::mem::take(&mut self.has_less) || self.pieces >= MOST_PIECES {
            keeper.replace(self.name, encode(self.all.values()));
            self.pieces = 1;
        } else {
            let changed = changed.iter().filter_map(|address| self.all.get(address));
            keeper.add(self.name, encode(changed));
            self.pieces += 1;
        }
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
            let is_marked = bookmarks.all.contains_key(&place.address);
            let weight = place.weight(now) + if is_marked { 500 } else { 0 };
            // Whoever types the start of an address mostly wants that one, and the shortest first.
            let begins = !start.is_empty() && place.short().to_lowercase().starts_with(start);
            ((begins, weight), place, is_marked)
        })
        .collect();
    found.sort_unstable_by(|(one, first, _), (other, second, _)| {
        (other, first.address.len(), &first.address).cmp(&(
            one,
            second.address.len(),
            &second.address,
        ))
    });
    let found = found.into_iter().take(most);
    found
        .map(|(_, place, is_marked)| (place.clone(), is_marked))
        .collect()
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_lowercase).collect()
}

fn encode<'a>(places: impl Iterator<Item = &'a Place>) -> Vec<u8> {
    let places: Vec<_> = places.collect();
    postcard::to_allocvec(&places).expect("this can always be written")
}

/// The address as it's kept, if it's one to go back to. Others, such as `data:`, are the page itself.
pub fn to_keep(address: &Url) -> Option<String> {
    if !matches!(address.scheme(), "http" | "https" | "file") {
        return None;
    }
    // Names and passwords don't belong in here.
    let before = &address[..Position::BeforeUsername];
    let kept = format!("{before}{}", &address[Position::BeforeHost..]);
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
        seconds => (seconds / DAY, "day"),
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
            history.visit(&url(address), title, NOW - days * DAY);
        }
        history
    }

    fn addresses(places: Vec<&Place>) -> Vec<&str> {
        places.into_iter().map(|it| &*it.address).collect()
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
    fn the_likeliest_page_comes_first() {
        let mut history = history(&[
            ("https://www.weather.test/today", "Today", 1),
            ("https://www.weather.test/", "Weather", 30),
            ("https://blog.test/", "About the weather", 0),
            ("https://blog.test/", "About the weather", 0),
        ]);
        let mut bookmarks = Places::new(Name::Bookmarks);
        bookmarks.visit(&url("https://wea.test/"), "Marked", NOW - 80 * DAY);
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

    #[test]
    fn old_pages_and_too_many_of_one_server_go() {
        let mut history = history(&[
            ("https://old.test/", "", 91),
            ("https://good.test/", "", 80),
        ]);
        for number in 0..MOST_OF_ONE + 10 {
            history.visit(&url(&format!("https://many.test/{number}")), "", NOW);
        }
        history.trim(NOW);
        assert_eq!(history.all.len(), MOST_OF_ONE + 1);
        assert!(history.has(&url("https://good.test/")));

        let mut bookmarks = Places::new(Name::Bookmarks);
        bookmarks.visit(&url("https://old.test/"), "", 0);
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
    fn times_are_said_in_words() {
        let ago = |seconds| ago(NOW - seconds, NOW);
        assert_eq!(ago(59), "Just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(2 * 3600), "2 hours ago");
        assert_eq!(ago(3 * DAY), "3 days ago");
    }
}
