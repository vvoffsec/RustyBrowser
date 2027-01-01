//! Blocks ads and trackers, with the rules of the filter lists in `lists`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use adblock::Engine;
use adblock::request::Request;
use net::blocker::{Blocker, Later, Load, Style};
use net_traits::pub_domains::reg_suffix;
use net_traits::request::Destination;
use servo::WebViewId;
use url::{Host, Position, Url};

use crate::dangers::DANGERS;

/// A page can make up an address of any length. Looking at all of it would keep every other request
/// waiting, because the engine looks at one address at a time. Hardly any rule is about what comes
/// this late.
const LONGEST: usize = 1024;

/// How often the engine sees the same word after the name of the server. For each word, also for one
/// that it has already seen, it tries all rules with that word, and some words have hundreds.
const MOST_REPEATED: usize = 3;

/// YouTube's player reads from these fields which ads to show, and when. The ads come from the same
/// servers as the videos, so the filter lists can't tell them apart.
const YOUTUBE_ADS: [&str; 3] = ["adPlacements", "adSlots", "playerAds"];

pub struct Blocking {
    /// The first page makes it ready, which takes a few milliseconds.
    engine: LazyLock<Engine>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The sites where the person turned blocking off, by the address of the main page.
    off: BTreeSet<String>,
    /// How many requests were blocked in each tab. Closed tabs stay here, with a few bytes each.
    counts: BTreeMap<WebViewId, u32>,
}

pub static BLOCKING: Blocking = Blocking {
    engine: LazyLock::new(|| {
        let mut engine = Engine::default();
        engine
            .deserialize(include_bytes!(concat!(env!("OUT_DIR"), "/lists.bin")))
            .expect("build.rs made this with the same version");
        engine
    }),
    state: Mutex::new(State {
        off: BTreeSet::new(),
        counts: BTreeMap::new(),
    }),
};

impl Blocking {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many requests were blocked in this tab. Nothing if the person turned blocking off for the
    /// site of its page, or if the page isn't from the web.
    pub fn count(&self, tab: WebViewId, page: &Url) -> Option<u32> {
        let site = site(page)?;
        let state = self.state();
        (!state.off.contains(&site)).then(|| state.counts.get(&tab).copied().unwrap_or(0))
    }

    /// Turns blocking off for these sites, and on for all others.
    pub fn set_off(&self, sites: BTreeSet<String>) {
        self.state().off = sites;
    }

    fn is_off(&self, top_site: Option<&Host>) -> bool {
        top_site.is_some_and(|site| self.state().off.contains(&site.to_string()))
    }

    fn is_unwanted(&self, load: &Load) -> bool {
        let kind = match load.destination {
            _ if load.is_web_socket => "websocket",
            Destination::Audio | Destination::Track | Destination::Video => "media",
            Destination::Embed | Destination::Object => "object",
            Destination::Font => "font",
            Destination::Frame | Destination::IFrame => "subdocument",
            Destination::Image => "image",
            Destination::None => "xmlhttprequest",
            Destination::Report => "csp_report",
            Destination::Script => "script",
            Destination::Style => "stylesheet",
            _ => "other",
        };
        let from = (load.from).map_or(String::new(), |host| format!("https://{host}/"));
        // It fails for addresses without a server, which are nothing to block.
        Request::new(start_of(load.url), &from, kind, "")
            .is_ok_and(|request| self.engine.check_network_request(&request).should_block())
    }
}

impl Blocker for Blocking {
    fn is_dangerous(&self, tab: Option<WebViewId>, page: &Url) -> Option<Later> {
        DANGERS.check(tab, page)
    }

    fn blocks(&self, load: &Load) -> bool {
        // The person wants to go to a document.
        if load.destination == Destination::Document
            || self.is_off(load.top_site)
            || !self.is_unwanted(load)
        {
            return false;
        }
        if let Some(tab) = load.tab {
            *self.state().counts.entry(tab).or_default() += 1;
        }
        true
    }

    fn hidden_fields(&self, load: &Load) -> &'static [&'static str] {
        let is_youtube = load.url.host_str().map(reg_suffix).is_some_and(|site| {
            matches!(
                site,
                "youtube.com" | "youtube-nocookie.com" | "youtubekids.com"
            )
        });
        if is_youtube && !self.is_off(load.top_site) {
            &YOUTUBE_ADS
        } else {
            &[]
        }
    }

    fn style(&self, top_site: Option<&Host>, page: &Url, names: Option<&[String]>) -> Style {
        if self.is_off(top_site) {
            return Style::default();
        }
        let page = self.engine.url_cosmetic_resources(start_of(page));
        let selectors = match names {
            None => page.hide_selectors.into_iter().collect(),
            Some(_) if page.generichide => vec![],
            Some(names) => {
                let with = |sign| names.iter().filter_map(move |name| name.strip_prefix(sign));
                (self.engine).hidden_class_id_selectors(with('.'), with('#'), &page.exceptions)
            }
        };
        Style {
            // One rule for each, because a mistake in one spoils the whole rule.
            rules: (selectors.iter())
                .map(|selector| format!("{selector}{{display:none!important}}\n"))
                .collect(),
            needs_names: !page.generichide,
        }
    }
}

/// What the rules look at. It ends where a word comes too often.
fn start_of(url: &Url) -> &str {
    let mut end = url[..Position::BeforePath].len();
    let url = &url[..Position::AfterQuery];
    let url = url.get(..LONGEST).unwrap_or(url);
    let Some(rest) = url.get(end..) else {
        return url;
    };
    let rest = rest.to_ascii_lowercase();
    let mut counts = HashMap::new();
    // The words of the engine.
    for word in rest.split(|sign: char| !sign.is_ascii_alphanumeric() && sign != '%') {
        let count = counts.entry(word).or_insert(0);
        *count += 1;
        if word.len() > 1 && *count > MOST_REPEATED {
            return &url[..end];
        }
        end += word.len() + 1;
    }
    url
}

/// As the checkpoint knows it from the address of the main page.
pub fn site(page: &Url) -> Option<String> {
    match page.host()?.to_owned() {
        _ if !matches!(page.scheme(), "http" | "https") => None,
        Host::Domain(domain) => Some(reg_suffix(&domain).to_owned()),
        address => Some(address.to_string()),
    }
}

#[cfg(test)]
mod tests {
    // Brings the list of domains that are shared by several people.
    use servo as _;

    use super::*;

    fn blocks(url: &str, from: &str, destination: Destination) -> bool {
        BLOCKING.blocks(&Load {
            tab: None,
            top_site: None,
            from: Some(&Host::Domain(from.into())),
            url: &Url::parse(url).unwrap(),
            destination,
            is_web_socket: false,
        })
    }

    #[test]
    fn only_youtube_has_fields_to_hide() {
        for (url, is_youtube) in [
            ("https://www.youtube.com/watch?v=a", true),
            ("https://www.youtube-nocookie.com/embed/a", true),
            ("https://youtube.com.example.com/watch?v=a", false),
            ("https://example.com/youtube.com", false),
        ] {
            let fields = BLOCKING.hidden_fields(&Load {
                tab: None,
                top_site: None,
                from: None,
                url: &Url::parse(url).unwrap(),
                destination: Destination::None,
                is_web_socket: false,
            });
            assert_eq!(!fields.is_empty(), is_youtube, "{url}");
        }
    }

    fn style(page: &str, names: Option<&[String]>) -> Style {
        BLOCKING.style(None, &Url::parse(page).unwrap(), names)
    }

    #[test]
    fn ads_and_trackers_are_blocked() {
        use Destination::*;
        for (url, kind) in [
            (
                "https://securepubads.g.doubleclick.net/tag/js/gpt.js",
                Script,
            ),
            ("https://www.google-analytics.com/analytics.js", Script),
            ("https://connect.facebook.net/en_US/fbevents.js", Script),
            ("https://alb.reddit.com/a.gif", Image),
            ("https://ad.doubleclick.net/ddm/adi/a", IFrame),
            // YouTube's player asks here for ads in the middle of a video.
            ("https://www.youtube.com/youtubei/v1/player/ad_break", None),
        ] {
            assert!(blocks(url, "www.reddit.com", kind), "{url}");
        }
    }

    #[test]
    fn everything_else_still_loads() {
        use Destination::*;
        for (url, kind) in [
            ("https://www.redditstatic.com/shreddit/en-US/app.js", Script),
            ("https://www.google.com/recaptcha/api.js", Script),
            (
                "https://challenges.cloudflare.com/turnstile/v0/api.js",
                Script,
            ),
            ("https://upload.wikimedia.org/a.png", Image),
            ("https://fonts.gstatic.com/s/a.woff2", Font),
            ("https://www.youtube.com/youtubei/v1/player", None),
            // The person wants to go there.
            ("https://ad.doubleclick.net/ddm/adi/a", Document),
        ] {
            assert!(!blocks(url, "www.reddit.com", kind), "{url}");
        }
    }

    #[test]
    fn a_very_long_address_is_blocked_by_its_start() {
        let url = format!("https://www.google-analytics.com/{}", "ad/".repeat(1 << 20));
        assert!(blocks(&url, "example.com", Destination::Image));
    }

    #[test]
    fn ads_of_the_page_itself_are_hidden() {
        let reddit = style("https://www.reddit.com/r/rust/", None);
        let rule = "shreddit-ad-post{display:none!important}\n";
        assert!(reddit.rules.contains(rule), "{}", reddit.rules);

        let page = "https://example.com/";
        assert!(style(page, None).needs_names);
        let names = [".ad-banner-top", "#ad_top", ".text", "#main"].map(String::from);
        let rules = style(page, Some(&names)).rules;
        assert!(rules.contains("ad_top"), "{rules}");
        assert!(
            !rules.contains(".text") && !rules.contains("#main"),
            "{rules}"
        );
    }

    /// Other pages would wait for it. Some words in an address make the engine search all of it again.
    #[test]
    fn a_very_long_address_takes_no_longer() {
        let start = "https://example.com/";
        for sign in ["#", "?", ""] {
            let words = format!("{sign}{}{}", "10/".repeat(254), "://10.0.0".repeat(1 << 20));
            let page = Url::parse(&format!("{start}{words}")).unwrap();
            assert!(start_of(&page).len() <= LONGEST);
        }
        let page = Url::parse(&format!("{start}?a#b")).unwrap();
        assert_eq!(start_of(&page), "https://example.com/?a");
    }

    #[test]
    fn an_address_ends_where_a_word_comes_too_often() {
        for (url, start) in [
            ("/Gif/gif/a.GIF?b=gif/loggly.js", "/Gif/gif/a.GIF?b="),
            ("/a/a/a/a/a/gif//////gifs", "/a/a/a/a/a/gif//////gifs"),
            ("/gif-gif_gif.gif", "/gif-gif_gif."),
        ] {
            // The name of the server always stays whole.
            let server = "https://gif.gif.gif.gif.example";
            let url = Url::parse(&format!("{server}{url}")).unwrap();
            assert_eq!(start_of(&url), format!("{server}{start}"));
        }
    }

    /// The rules become a style sheet, and must not be able to do more than hide.
    #[test]
    fn the_lists_have_only_selectors() {
        for page in ["https://www.reddit.com/", "https://example.com/"] {
            for rule in style(page, None).rules.lines() {
                let selector = rule.strip_suffix("{display:none!important}").unwrap();
                assert!(!selector.contains(['{', '}', '@']), "{selector}");
            }
        }
    }

    #[test]
    fn blocking_can_be_turned_off_for_a_site() {
        let page = Url::parse("https://www.turned-off.co.uk/a").unwrap();
        let tab = servo_base::id::TEST_WEBVIEW_ID;
        let site = Host::Domain("turned-off.co.uk".into());
        let load = Load {
            tab: Some(tab),
            top_site: Some(&site),
            from: Some(&site),
            url: &Url::parse("https://www.google-analytics.com/analytics.js").unwrap(),
            destination: Destination::Script,
            is_web_socket: false,
        };
        assert_eq!(BLOCKING.count(tab, &page), Some(0));
        assert!(BLOCKING.blocks(&load));
        assert_eq!(BLOCKING.count(tab, &page), Some(1));

        BLOCKING.set_off(["turned-off.co.uk".into()].into());
        assert_eq!(BLOCKING.count(tab, &page), None);
        assert!(!BLOCKING.blocks(&load));
        assert!(BLOCKING.style(Some(&site), &page, None).rules.is_empty());
        let video = Load {
            url: &Url::parse("https://www.youtube.com/embed/a").unwrap(),
            ..load
        };
        assert!(BLOCKING.hidden_fields(&video).is_empty());
        BLOCKING.set_off(BTreeSet::new());
        assert!(BLOCKING.blocks(&load));
        assert_eq!(BLOCKING.count(tab, &page), Some(2));
    }
}
