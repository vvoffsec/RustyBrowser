//! What the person has chosen for the browser.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use servo::Theme;
use servo_constellation_traits::Permission;
use url::Url;

use crate::places;

/// The sizes of pages that the person can choose from, in percent.
pub const ZOOMS: [(u16, &str); 6] = [
    (80, "80%"),
    (90, "90%"),
    (100, "100%"),
    (110, "110%"),
    (125, "125%"),
    (150, "150%"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Colors {
    /// As the system has them.
    #[default]
    System,
    Light,
    Dark,
}

impl Colors {
    pub const ALL: [(Self, &str); 3] = [
        (Self::System, "Like the system"),
        (Self::Light, "Light"),
        (Self::Dark, "Dark"),
    ];

    pub fn theme(self) -> Option<Theme> {
        match self {
            Self::System => None,
            Self::Light => Some(Theme::Light),
            Self::Dark => Some(Theme::Dark),
        }
    }
}

/// Where words go that aren't an address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Search {
    #[default]
    DuckDuckGo,
    Brave,
    Startpage,
    Google,
    Bing,
}

impl Search {
    pub const ALL: [(Self, &str); 5] = [
        (Self::DuckDuckGo, "DuckDuckGo"),
        (Self::Brave, "Brave"),
        (Self::Startpage, "Startpage"),
        (Self::Google, "Google"),
        (Self::Bing, "Bing"),
    ];

    /// The words are added to its end.
    pub fn address(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "https://duckduckgo.com/?q=",
            Self::Brave => "https://search.brave.com/search?q=",
            Self::Startpage => "https://www.startpage.com/do/search?q=",
            Self::Google => "https://www.google.com/search?q=",
            Self::Bing => "https://www.bing.com/search?q=",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub colors: Colors,
    pub search: Search,
    /// How large pages are, in percent.
    pub zoom: u16,
    /// The websites that the person wants in another size.
    pub zooms: BTreeMap<String, u16>,
    /// Whether the tabs from last time come back at the start.
    pub brings_tabs_back: bool,
    pub keeps_history: bool,
    /// Whether the bookmarks have a row below the address.
    pub shows_bookmarks: bool,
    /// Whether an empty tab shows the websites that the person opens most.
    pub shows_most_visited: bool,
    /// Those that it leaves out.
    pub not_at_start: BTreeSet<String>,
    /// Whether MP4 videos can use Cisco's library. Only Linux needs it.
    pub openh264: bool,
    /// Whether to warn about websites that Google takes for dangerous.
    pub warns: bool,
    pub checks_spelling: bool,
    /// Those that are right although they're in no dictionary.
    pub own_words: BTreeSet<String>,
    /// The websites that can show ads.
    pub with_ads: BTreeSet<String>,
    /// What the person has allowed, by the origin of the website, and what no website may ask again.
    pub allowed: BTreeSet<(String, Permission)>,
    pub refused: BTreeSet<(String, Permission)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            colors: Colors::default(),
            search: Search::default(),
            zoom: 100,
            zooms: BTreeMap::new(),
            brings_tabs_back: false,
            keeps_history: true,
            shows_bookmarks: false,
            shows_most_visited: true,
            not_at_start: BTreeSet::new(),
            openh264: true,
            warns: true,
            checks_spelling: true,
            own_words: BTreeSet::new(),
            with_ads: BTreeSet::new(),
            allowed: BTreeSet::new(),
            refused: BTreeSet::new(),
        }
    }
}

impl Settings {
    pub fn read(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }

    /// Makes the same change here that leads from `before` to `after`.
    pub fn change(&mut self, before: &Self, after: &Self) {
        fn follow<T: Clone + PartialEq>(now: &mut T, before: &T, after: &T) {
            if before != after {
                now.clone_from(after);
            }
        }
        fn follow_all<T: Clone + Ord>(
            now: &mut BTreeSet<T>,
            before: &BTreeSet<T>,
            after: &BTreeSet<T>,
        ) {
            now.retain(|it| !before.contains(it) || after.contains(it));
            now.extend(after.difference(before).cloned());
        }
        // Without a rest, so that none can be left out.
        let Self {
            colors,
            search,
            zoom,
            zooms,
            brings_tabs_back,
            keeps_history,
            shows_bookmarks,
            shows_most_visited,
            not_at_start,
            openh264,
            warns,
            checks_spelling,
            own_words,
            with_ads,
            allowed,
            refused,
        } = self;
        follow(colors, &before.colors, &after.colors);
        follow(search, &before.search, &after.search);
        follow(zoom, &before.zoom, &after.zoom);
        zooms.retain(|site, _| !before.zooms.contains_key(site) || after.zooms.contains_key(site));
        let new = after.zooms.iter();
        let new = new.filter(|(site, zoom)| before.zooms.get(*site) != Some(zoom));
        zooms.extend(new.map(|(site, zoom)| (site.clone(), *zoom)));
        follow(
            brings_tabs_back,
            &before.brings_tabs_back,
            &after.brings_tabs_back,
        );
        follow(keeps_history, &before.keeps_history, &after.keeps_history);
        follow(
            shows_bookmarks,
            &before.shows_bookmarks,
            &after.shows_bookmarks,
        );
        follow(
            shows_most_visited,
            &before.shows_most_visited,
            &after.shows_most_visited,
        );
        follow(openh264, &before.openh264, &after.openh264);
        follow(warns, &before.warns, &after.warns);
        follow(
            checks_spelling,
            &before.checks_spelling,
            &after.checks_spelling,
        );
        follow_all(own_words, &before.own_words, &after.own_words);
        follow_all(with_ads, &before.with_ads, &after.with_ads);
        follow_all(not_at_start, &before.not_at_start, &after.not_at_start);
        follow_all(allowed, &before.allowed, &after.allowed);
        follow_all(refused, &before.refused, &after.refused);
    }

    pub fn write(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("this can always be written")
    }

    /// The person has decided what this website may do.
    pub fn permit(&mut self, origin: String, permission: Permission, is_allowed: bool) {
        let what = (origin, permission);
        self.allowed.remove(&what);
        self.refused.remove(&what);
        let all = if is_allowed {
            &mut self.allowed
        } else {
            &mut self.refused
        };
        all.insert(what);
    }

    /// All that the person has decided about websites.
    pub fn permissions(&self) -> BTreeMap<(String, Permission), bool> {
        let allowed = self.allowed.iter().map(|what| (what.clone(), true));
        let refused = self.refused.iter().map(|what| (what.clone(), false));
        allowed.chain(refused).collect()
    }

    pub fn zoom(&self) -> f32 {
        f32::from(self.zoom.clamp(50, 300)) / 100.0
    }

    /// For the page at this address.
    pub fn zoom_at(&self, address: &Url) -> f32 {
        let zoom = self.zooms.get(&places::site(address.as_str()));
        zoom.map_or(self.zoom(), |zoom| {
            f32::from(*zoom.clamp(&25, &500)) / 100.0
        })
    }

    /// The person wants this page and all others of its website in this size.
    pub fn set_zoom_at(&mut self, address: &Url, zoom: f32) {
        let site = places::site(address.as_str());
        let percent = (zoom * 100.0).round() as u16;
        if percent == self.zoom {
            self.zooms.remove(&site);
        } else {
            self.zooms.insert(site, percent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_of_other_versions_can_be_read() {
        let chosen = Settings {
            colors: Colors::Dark,
            with_ads: ["a.example".into()].into(),
            ..Settings::default()
        };
        assert_eq!(Settings::read(&chosen.write()), Some(chosen));
        let read = Settings::read(br#"{"zoom": 9, "newer": 1}"#).unwrap();
        assert_eq!((read.zoom(), read.openh264), (0.5, true));
        assert_eq!(Settings::read(br#"{"search": "Newer"}"#), None);
    }

    #[test]
    fn a_change_leaves_everything_else() {
        let of = |colors, keeps_history, with_ads: &[&str]| Settings {
            colors,
            keeps_history,
            with_ads: with_ads.iter().map(|site| site.to_string()).collect(),
            ..Settings::default()
        };
        let mut now = of(Colors::Dark, false, &["a.example", "b.example"]);
        let before = of(Colors::System, true, &["a.example"]);
        now.change(&before, &of(Colors::Light, true, &["c.example"]));
        let expected = of(Colors::Light, false, &["b.example", "c.example"]);
        assert_eq!(now, expected);
    }

    #[test]
    fn a_website_has_its_own_zoom() {
        let of = |address: &str| Url::parse(address).unwrap();
        let [one, same, other] = [
            "https://a.example/1",
            "http://www.a.example:8080/",
            "https://b.example/",
        ]
        .map(of);
        let usual = Settings {
            zoom: 110,
            ..Settings::default()
        };
        let mut settings = usual.clone();
        settings.set_zoom_at(&one, 0.67);
        assert_eq!(
            [&one, &same, &other].map(|it| settings.zoom_at(it)),
            [0.67, 0.67, 1.1]
        );
        assert_eq!(Settings::read(&settings.write()).as_ref(), Some(&settings));

        // Something else was changed before the disk was read.
        let mut now = usual.clone();
        now.set_zoom_at(&other, 2.0);
        now.change(&usual, &settings);
        assert_eq!([&one, &other].map(|it| now.zoom_at(it)), [0.67, 2.0]);
        // The usual size isn't worth remembering.
        let before = now.clone();
        now.set_zoom_at(&same, 1.1);
        settings.change(&before, &now);
        assert_eq!(settings, usual);
    }

    #[test]
    fn a_website_has_one_answer_for_each_permission() {
        use Permission::{Location, Notifications};

        let site = || String::from("https://a.example");
        let mut settings = Settings::default();
        settings.permit(site(), Location, true);
        settings.permit(site(), Notifications, true);
        settings.permit(site(), Notifications, false);
        let expected = [((site(), Location), true), ((site(), Notifications), false)];
        assert_eq!(settings.permissions(), expected.into());
        assert_eq!(Settings::read(&settings.write()), Some(settings));
    }
}
