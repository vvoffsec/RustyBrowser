//! Cleans text that comes from a page before the system, the terminal or a person gets to see it.

use net_traits::pub_domains::reg_suffix;
use url::{Host, Origin, Position, Url};

/// Longer titles don't fit on a screen, and some systems can't handle very long ones.
const LONGEST_TITLE: usize = 100;
/// Wider than any window.
const LONGEST_PATH: usize = 1000;

/// The window title: the site, and then the page's own title.
///
/// The site always comes first, and only the site is in square brackets, so that a page can't use
/// its title to look like another site.
pub fn window_title(url: Option<&Url>, page_title: Option<&str>) -> String {
    let mut title = String::new();
    if let Some(url) = url {
        let (site, is_secure) = site(url);
        let warning = if is_secure { "" } else { ", not secure" };
        title += &format!("[{site}{warning}] ");
    }
    let page_title: String = page_title
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            '[' | '\u{ff3b}' => '(',
            ']' | '\u{ff3d}' => ')',
            _ => c,
        })
        .collect();
    let page_title = clean(&page_title, LONGEST_TITLE);
    if !page_title.is_empty() {
        title += &format!("{page_title} - ");
    }
    title + "RustyBrowser"
}

/// An address as the bar shows it. Everything but the site is chosen freely by its owner, and may
/// look like the address of another site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub before: String,
    pub site: String,
    pub after: String,
    pub is_secure: bool,
}

impl Address {
    pub fn of(url: &Url) -> Self {
        let (site, is_secure) = site(url);
        let name = url.domain().unwrap_or_default();
        let before = name.strip_suffix(site_name(name)).unwrap_or_default();
        // The other kinds are only text that the page made up.
        let after = if matches!(url.scheme(), "http" | "https" | "file") {
            clean(&url[Position::BeforePath..], LONGEST_PATH)
        } else {
            String::new()
        };
        Self {
            before: before.into(),
            site,
            after: if after == "/" { String::new() } else { after },
            is_secure,
        }
    }
}

/// Where a link leads. Short enough for one line, with the site always in it.
pub fn link(url: &Url) -> String {
    let address = Address::of(url);
    if !matches!(url.scheme(), "http" | "https" | "file") {
        return address.site;
    }
    let scheme = if address.is_secure { "" } else { "http://" };
    let whole = format!(
        "{scheme}{}{}{}",
        address.before, address.site, address.after
    );
    clean(&whole, 300)
}

/// As much of what [`link`] says as fits. What is before the site is cut off at its start, and the site
/// too if it's very long, because the rest can look like the name of another site. What comes after
/// the site can still be too long.
pub fn fit_link(link: &str, fits: impl Fn(&str) -> bool) -> String {
    let start = if link.starts_with("http://") { 7 } else { 0 };
    let end = link[start..].find('/').map_or(link.len(), |it| start + it);
    let (site, after) = link.split_at(end);
    if fits(site) {
        return link.into();
    }
    let places = site.char_indices().map(|(place, _)| place);
    let places: Vec<_> = places.skip(start).collect();
    let first = places.partition_point(|place| !fits(&format!("…{}", &site[*place..])));
    let first = places.get(first).copied().unwrap_or(end);
    format!("…{}{after}", &site[first..])
}

/// What the person gets to edit. A name and a password in front of the site could look like another
/// site, and push the real one out of sight.
pub fn to_edit(url: Option<&Url>) -> String {
    let Some(mut url) = url.cloned() else {
        return String::new();
    };
    // Those that can't have them don't have any.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.into()
}

/// The part of the address that says whose page it is, and whether nobody on the way can change the
/// page. That part is the registered domain: everything before it can be chosen freely by its owner,
/// to look like another site. International names stay in the form that starts with `xn--`, because
/// many letters look the same.
fn site(url: &Url) -> (String, bool) {
    // Pages with a `blob:` address belong to the site that made them.
    let Origin::Tuple(scheme, host, port) = url.origin() else {
        // Any other scheme could look like the name of a site.
        let kind = match url.scheme() {
            "about" if url.as_str() == "about:blank" => "about:blank",
            known @ ("about" | "blob" | "data" | "file") => known,
            _ => "unknown page",
        };
        return (kind.into(), true);
    };
    let mut site = match host {
        Host::Domain(domain) => site_name(&domain).to_owned(),
        address => address.to_string(),
    };
    let is_secure = scheme == "https";
    let default_port = if is_secure { 443 } else { 80 };
    if port != default_port {
        site += &format!(":{port}");
    }
    (site, is_secure)
}

/// The registered domain in the name of a server.
fn site_name(host: &str) -> &str {
    // No server can have such a name, and it would take very long to look for its site.
    if host.len() > 254 {
        "invalid address"
    } else {
        reg_suffix(host)
    }
}

/// Puts text on one line of at most `longest` characters, without characters that can't be seen or
/// that control how other text is shown.
pub fn clean(text: &str, longest: usize) -> String {
    let mut clean = String::new();
    let mut length = 0;
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() {
            space = true;
            continue;
        }
        if is_invisible(c) {
            continue;
        }
        if space && length > 0 {
            clean.push(' ');
            length += 1;
        }
        space = false;
        if length >= longest {
            clean.push('…');
            break;
        }
        clean.push(c);
        length += 1;
    }
    clean
}

/// Characters that set the direction of the text around them, or that take no space. Those that
/// join letters or emoji (U+200C and U+200D) are needed to write some languages.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}'
        | '\u{34f}'
        | '\u{61c}'
        | '\u{180e}'
        | '\u{200b}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e0fff}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Brings the list of domains that are shared by several people, such as `github.io`.
    use servo as _;

    fn title(address: &str, page_title: &str) -> String {
        window_title(Some(&Url::parse(address).unwrap()), Some(page_title))
    }

    #[test]
    fn the_title_starts_with_the_registered_domain() {
        for (address, site) in [
            ("https://example.com/page", "example.com"),
            (
                "https://bank.test.www.login.example.co.uk/",
                "example.co.uk",
            ),
            ("https://someone.github.io/", "someone.github.io"),
            ("https://example.com:8443/", "example.com:8443"),
            ("http://www.example.com/", "example.com, not secure"),
            ("http://127.0.0.1:8000/", "127.0.0.1:8000, not secure"),
            ("https://[::1]/", "[::1]"),
            ("https://bank.test@example.com/", "example.com"),
            ("blob:https://www.example.com/1-2", "example.com"),
            ("data:text/html,https://bank.test", "data"),
            ("about:blank", "about:blank"),
            ("file:///page.html", "file"),
            ("bank.test:page", "unknown page"),
        ] {
            let expected = format!("[{site}] Hello - RustyBrowser");
            assert_eq!(title(address, "Hello"), expected);
        }
    }

    #[test]
    fn the_site_of_a_link_stays_in_sight() {
        let cut = |link: &str, most| fit_link(link, |text| text.chars().count() <= most);
        let long = "http://bank.test.www.evil.example/page/with/more";
        assert_eq!(cut(long, 33), long);
        assert_eq!(cut(long, 32), "…bank.test.www.evil.example/page/with/more");
        assert_eq!(cut(long, 14), "….evil.example/page/with/more");
        assert_eq!(cut(long, 5), "…mple/page/with/more");
        assert_eq!(cut(long, 0), "…/page/with/more");
        assert_eq!(cut("a.evil.example", 13), "…evil.example");
        assert_eq!(cut("", 5), "");
    }

    #[test]
    fn the_site_stands_out_in_an_address() {
        for (address, before, site, after, is_secure) in [
            ("https://example.com/", "", "example.com", "", true),
            (
                "https://bank.test.login.example.co.uk/a?b#c",
                "bank.test.login.",
                "example.co.uk",
                "/a?b#c",
                true,
            ),
            (
                "http://www.example.com:81/",
                "www.",
                "example.com:81",
                "",
                false,
            ),
            (
                "https://bank.test@example.com/",
                "",
                "example.com",
                "",
                true,
            ),
            ("https://127.0.0.1/a", "", "127.0.0.1", "/a", true),
            ("https://[::1]/", "", "[::1]", "", true),
            ("blob:https://example.com/1-2", "", "example.com", "", true),
            ("data:text/html,https://bank.test", "", "data", "", true),
            ("about:blank", "", "about:blank", "", true),
            ("file:///home/a.html", "", "file", "/home/a.html", true),
            ("bank.test:page", "", "unknown page", "", true),
        ] {
            let expected = Address {
                before: before.into(),
                site: site.into(),
                after: after.into(),
                is_secure,
            };
            assert_eq!(Address::of(&Url::parse(address).unwrap()), expected);
        }
    }

    #[test]
    fn a_name_that_is_too_long_is_not_shown() {
        let address = format!("https://{}example.com/", "a.".repeat(1000));
        assert_eq!(title(&address, ""), "[invalid address] RustyBrowser");
        let shown = Address::of(&Url::parse(&address).unwrap());
        assert_eq!((&*shown.before, &*shown.site), ("", "invalid address"));
    }

    #[test]
    fn names_that_look_alike_are_told_apart() {
        // The first letter is Cyrillic.
        let title = title("https://\u{430}pple.com/", "Hello");
        assert_eq!(title, "[xn--pple-43d.com] Hello - RustyBrowser");
    }

    #[test]
    fn a_page_title_cannot_look_like_a_site() {
        assert_eq!(
            title("https://a.example/", "[bank.test] \u{ff3b}Hello]"),
            "[a.example] (bank.test) (Hello) - RustyBrowser"
        );
        assert_eq!(title("https://a.example/", ""), "[a.example] RustyBrowser");
        assert_eq!(window_title(None, None), "RustyBrowser");
    }

    #[test]
    fn text_is_cleaned() {
        assert_eq!(
            clean("\n a\0b \t\r\n c\u{1b}[31m\u{2029}\u{85}", 100),
            "a b c [31m"
        );
        assert_eq!(
            clean("a\u{202e}b\u{2066}c\u{200f}d\u{feff}e\u{e0041}", 100),
            "abcde"
        );
        // Languages from right to left, and joined emoji.
        for text in ["שלום", "می\u{200c}خواهم", "👩\u{200d}💻", "日本語"] {
            assert_eq!(clean(text, 100), text);
        }
    }

    #[test]
    fn text_is_cut_off() {
        assert_eq!(clean("abc", 3), "abc");
        assert_eq!(clean("abc  \n", 3), "abc");
        assert_eq!(clean("abcd", 3), "abc…");
        assert_eq!(clean(&"é ".repeat(1_000_000), 100).chars().count(), 101);
    }
}
