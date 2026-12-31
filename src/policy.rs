//! Decisions about what web content may do.

use std::path::Path;

use url::{Host, Url};

use crate::settings::Search;

/// Where the address bar leads, or what the browser is started with. What isn't an address, or not
/// clearly one, is searched for. Nowhere if it's a file that can't be opened, because its name is
/// nothing for the search engine.
pub fn destination(input: &str, search: Search) -> Option<Url> {
    address(input).unwrap_or_else(|| {
        let words = url::form_urlencoded::byte_serialize(input.trim().as_bytes());
        let url = format!("{}{}", search.address(), words.collect::<String>());
        Some(Url::parse(&url).expect("the words are encoded"))
    })
}

/// Whether this may be opened, wherever it comes from. Windows would send the person's name and a form of
/// their password to the computer that a file is on.
pub fn may_open(url: &Url) -> bool {
    url.scheme() != "file" || !url.has_host()
}

/// Whether the search engine gets this.
pub fn is_search(input: &str) -> bool {
    address(input).is_none()
}

/// Nothing if it isn't an address. The inner one is missing if it's a file that can't be opened.
fn address(input: &str) -> Option<Option<Url>> {
    let input = input.trim();
    if names_file(input) {
        let url = if Path::new(input).is_absolute() {
            Url::from_file_path(input).ok()
        } else {
            Url::parse(input).ok()
        };
        return Some(url.filter(|url| url.scheme() == "file" && may_open(url)));
    }
    let url = parse_address(input).ok();
    url.filter(|url| is_address(input, url)).map(Some)
}

fn names_file(input: &str) -> bool {
    let starts_with =
        |start: &str| (input.get(..start.len())).is_some_and(|it| it.eq_ignore_ascii_case(start));
    let has_drive =
        matches!(input.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic());
    has_drive || ["/", "~/", "\\\\", "file:"].into_iter().any(starts_with)
}

/// Whether a person who typed `input` meant `url`, which is what it was understood as.
fn is_address(input: &str, url: &Url) -> bool {
    let names_scheme = (input.split_once(':'))
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(url.scheme()));
    if names_scheme {
        return true;
    }
    let host = input.split(['/', '?', '#']).next().unwrap_or_default();
    if host.contains(char::is_whitespace) {
        return false;
    }
    if !url.username().is_empty() {
        // Without a password it's an email address, for example. A password isn't for the search engine.
        return url.password().is_some() && url.username() != "mailto";
    }
    match url.host() {
        Some(Host::Domain(name)) => {
            name == "localhost"
                || input.contains('/') && !input.contains(char::is_whitespace)
                // `url.port()` leaves out the usual one.
                || host.split_once(':').is_some_and(|(_, port)| !port.is_empty())
                || name.trim_end_matches('.').contains('.')
        }
        // `1.5` would be one too.
        Some(Host::Ipv4(_)) => host.split('.').count() == 4,
        Some(Host::Ipv6(_)) => true,
        None => false,
    }
}

/// Turns what a person typed into a URL. An address without a scheme gets `https://`.
fn parse_address(input: &str) -> Result<Url, url::ParseError> {
    let input = input.trim();
    match Url::parse(input) {
        Ok(url) if !may_open(&url) => Err(url::ParseError::InvalidDomainCharacter),
        // `localhost:8000` and `example.com:8080` parse as a scheme followed by a path.
        Ok(url) if url.has_host() || matches!(url.scheme(), "about" | "data" | "file") => Ok(url),
        // Its scheme isn't the name of a server.
        parsed
            if input
                .split_once(':')
                .is_some_and(|(_, rest)| rest.starts_with("//")) =>
        {
            Err(parsed.err().unwrap_or(url::ParseError::EmptyHost))
        }
        _ => Url::parse(&format!("https://{input}")),
    }
}

/// Whether a page may navigate itself, or a frame, to `url`.
///
/// Local files are only opened when the person names one, which is then `opened`, so a website can
/// never send the browser to a file on the computer.
pub fn page_may_navigate_to(url: &Url, opened: Option<&Url>) -> bool {
    match url.scheme() {
        "http" | "https" | "blob" | "data" => true,
        "about" => matches!(url.path(), "blank" | "srcdoc"),
        "file" => Some(url) == opened,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(input: &str) -> Url {
        Url::parse(input).unwrap()
    }

    #[test]
    fn addresses_without_a_scheme_use_https() {
        assert_eq!(
            parse_address("example.com").unwrap(),
            url("https://example.com/")
        );
        assert_eq!(
            parse_address(" localhost:8000/a ").unwrap(),
            url("https://localhost:8000/a")
        );
    }

    #[test]
    fn words_are_searched_for() {
        for words in [
            "rust browser",
            "rust",
            "what is example.com",
            "either/or both",
            "someone@example.com",
            "mailto:someone@example.com",
            "http://exa mple.com/",
            "http://:80/a",
            "resource:///a",
            "1.5",
            "end.",
            "note:",
            "c++: how?",
            "javascript:alert(1)",
            "",
        ] {
            let url = destination(words, Search::DuckDuckGo).unwrap();
            assert_eq!(url.domain(), Some("duckduckgo.com"), "{words}");
            let query: Vec<_> = url.query_pairs().collect();
            assert_eq!(query, [("q".into(), words.into())]);
        }
    }

    #[test]
    fn addresses_are_opened() {
        for (input, address) in [
            ("example.com", "https://example.com/"),
            (" Example.com/a ", "https://example.com/a"),
            ("http://example.com", "http://example.com/"),
            ("HTTP://example.com", "http://example.com/"),
            ("printer/", "https://printer/"),
            ("printer:8080", "https://printer:8080/"),
            ("printer:443", "https://printer/"),
            ("localhost", "https://localhost/"),
            ("127.0.0.1", "https://127.0.0.1/"),
            ("[::1]:80", "https://[::1]:80/"),
            // The search engine must not get the password.
            ("me:secret@example.com/a", "https://me:secret@example.com/a"),
            ("me:secret@printer", "https://me:secret@printer/"),
            ("10.0.0.1:8080/a b", "https://10.0.0.1:8080/a%20b"),
            ("nas.local/a b", "https://nas.local/a%20b"),
            ("localhost/a b", "https://localhost/a%20b"),
            ("about:blank", "about:blank"),
            ("file:///tmp/a.html", "file:///tmp/a.html"),
        ] {
            assert_eq!(
                destination(input, Search::DuckDuckGo),
                Some(url(address)),
                "{input}"
            );
        }
    }

    #[test]
    fn files_are_never_searched_for() {
        for input in [
            "file://server/share",
            "FILE://server/a b",
            r"\\server\share\a b",
            "~/a b.txt",
        ] {
            assert_eq!(destination(input, Search::DuckDuckGo), None, "{input}");
        }
        let (unix, windows) = ("/tmp/a b.txt", r"C:\tmp\a b.txt");
        let (path, other, address) = if cfg!(windows) {
            (windows, unix, "file:///C:/tmp/a%20b.txt")
        } else {
            (unix, windows, "file:///tmp/a%20b.txt")
        };
        assert_eq!(destination(path, Search::DuckDuckGo), Some(url(address)));
        assert_eq!(destination(other, Search::DuckDuckGo), None);
    }

    #[test]
    fn full_addresses_are_kept() {
        for address in [
            "http://127.0.0.1:8000/",
            "file:///tmp/page.html",
            "about:blank",
        ] {
            assert_eq!(parse_address(address).unwrap(), url(address));
        }
    }

    #[test]
    fn pages_can_reach_the_web_but_not_local_files() {
        let start = url("https://example.com/");
        assert!(page_may_navigate_to(
            &url("https://servo.org/"),
            Some(&start)
        ));
        assert!(page_may_navigate_to(&url("about:blank"), Some(&start)));
        assert!(!page_may_navigate_to(
            &url("file:///etc/passwd"),
            Some(&start)
        ));
        assert!(!page_may_navigate_to(&url("about:config"), Some(&start)));
        assert!(!page_may_navigate_to(
            &url("ssh://example.com/"),
            Some(&start)
        ));
    }

    #[test]
    fn a_file_that_the_person_opens_can_open_only_itself() {
        let start = url("file:///tmp/page.html");
        assert!(page_may_navigate_to(&start, Some(&start)));
        assert!(!page_may_navigate_to(
            &url("file:///tmp/other.html"),
            Some(&start)
        ));
    }
}
