//! Cleans text that comes from a page before the system, the terminal or a person gets to see it.

use net_traits::pub_domains::reg_suffix;
use url::{Host, Origin, Url};

/// Longer titles don't fit on a screen, and some systems can't handle very long ones.
const LONGEST_TITLE: usize = 100;

/// The window title: the site, since there is no address bar yet, and then the page's own title.
///
/// The site always comes first, and only the site is in square brackets, so that a page can't use
/// its title to look like another site.
pub fn window_title(url: Option<&Url>, page_title: Option<&str>) -> String {
    let mut title = String::new();
    if let Some(url) = url {
        title += &format!("[{}] ", site(url));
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

/// The part of the address that says whose page it is. That is the registered domain: everything
/// before it can be chosen freely by its owner, to look like another site. International names stay
/// in the form that starts with `xn--`, because many letters look the same.
fn site(url: &Url) -> String {
    // Pages with a `blob:` address belong to the site that made them.
    let Origin::Tuple(scheme, host, port) = url.origin() else {
        // Any other scheme could look like the name of a site.
        return match url.scheme() {
            known @ ("about" | "blob" | "data" | "file") => known,
            _ => "unknown page",
        }
        .to_owned();
    };
    let mut site = match host {
        // No server can have such a name, and it would take very long to look for its site.
        Host::Domain(domain) if domain.len() > 254 => "invalid address".to_owned(),
        Host::Domain(domain) => reg_suffix(&domain).to_owned(),
        address => address.to_string(),
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    if port != default_port {
        site += &format!(":{port}");
    }
    if scheme != "https" {
        site += ", not secure";
    }
    site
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
            ("about:blank", "about"),
            ("file:///page.html", "file"),
            ("bank.test:page", "unknown page"),
        ] {
            let expected = format!("[{site}] Hello - RustyBrowser");
            assert_eq!(title(address, "Hello"), expected);
        }
    }

    #[test]
    fn a_name_that_is_too_long_is_not_shown() {
        let address = format!("https://{}example.com/", "a.".repeat(1000));
        assert_eq!(title(&address, ""), "[invalid address] RustyBrowser");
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
