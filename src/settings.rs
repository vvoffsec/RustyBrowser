//! What the person has chosen for the browser.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use servo::Theme;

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
    /// How large pages are at first, in percent.
    pub zoom: u16,
    /// Whether the tabs from last time come back at the start.
    pub brings_tabs_back: bool,
    pub keeps_history: bool,
    /// Whether MP4 videos can use Cisco's library. Only Linux needs it.
    pub openh264: bool,
    /// The websites that can show ads.
    pub with_ads: BTreeSet<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            colors: Colors::default(),
            search: Search::default(),
            zoom: 100,
            brings_tabs_back: false,
            keeps_history: true,
            openh264: true,
            with_ads: BTreeSet::new(),
        }
    }
}

impl Settings {
    /// If they can't be read, all of them are as they were at first.
    pub fn read(bytes: &[u8]) -> Self {
        serde_json::from_slice(bytes).unwrap_or_default()
    }

    /// Takes in those from the disk. What the person has changed already stays.
    pub fn come_after(&mut self, kept: &Self) {
        fn choose<T: Clone + PartialEq>(now: &mut T, first: T, kept: &T) {
            if *now == first {
                *now = kept.clone();
            }
        }
        // Names all of them, so that none can be missing here.
        let Self {
            colors,
            search,
            zoom,
            brings_tabs_back,
            keeps_history,
            openh264,
            with_ads,
        } = self;
        let first = Self::default();
        choose(colors, first.colors, &kept.colors);
        choose(search, first.search, &kept.search);
        choose(zoom, first.zoom, &kept.zoom);
        let tabs_back = first.brings_tabs_back;
        choose(brings_tabs_back, tabs_back, &kept.brings_tabs_back);
        choose(keeps_history, first.keeps_history, &kept.keeps_history);
        choose(openh264, first.openh264, &kept.openh264);
        with_ads.extend(kept.with_ads.iter().cloned());
    }

    pub fn write(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("this can always be written")
    }

    pub fn zoom(&self) -> f32 {
        f32::from(self.zoom.clamp(50, 300)) / 100.0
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
        assert_eq!(Settings::read(&chosen.write()), chosen);
        let read = Settings::read(br#"{"zoom": 9, "newer": 1}"#);
        assert_eq!((read.zoom(), read.openh264), (0.5, true));
        assert_eq!(Settings::read(b"?"), Settings::default());
    }

    #[test]
    fn what_was_kept_comes_before_early_changes() {
        let kept = Settings {
            colors: Colors::Dark,
            search: Search::Brave,
            keeps_history: false,
            openh264: false,
            with_ads: ["a.example".into()].into(),
            ..Settings::default()
        };
        let mut settings = Settings {
            colors: Colors::Light,
            with_ads: ["b.example".into()].into(),
            ..Settings::default()
        };
        settings.come_after(&kept);
        let both = Settings {
            colors: Colors::Light,
            with_ads: ["a.example".into(), "b.example".into()].into(),
            ..kept
        };
        assert_eq!(settings, both);
    }
}
