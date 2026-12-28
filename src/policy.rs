//! Decisions about what web content may do.

use url::Url;

/// Turns what a person typed into a URL. An address without a scheme gets `https://`.
pub fn parse_address(input: &str) -> Result<Url, url::ParseError> {
    let input = input.trim();
    match Url::parse(input) {
        // `localhost:8000` and `example.com:8080` parse as a scheme followed by a path.
        Ok(url) if url.has_host() || matches!(url.scheme(), "about" | "data" | "file") => Ok(url),
        _ => Url::parse(&format!("https://{input}")),
    }
}

/// Whether a page may navigate itself, or a frame, to `url`.
///
/// Local files are only opened when the person names one on the command line, so a website can
/// never send the browser to a file on the computer.
pub fn page_may_navigate_to(url: &Url, start_url: &Url) -> bool {
    match url.scheme() {
        "http" | "https" | "blob" | "data" => true,
        "about" => matches!(url.path(), "blank" | "srcdoc"),
        "file" => url == start_url,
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
        assert!(page_may_navigate_to(&url("https://servo.org/"), &start));
        assert!(page_may_navigate_to(&url("about:blank"), &start));
        assert!(!page_may_navigate_to(&url("file:///etc/passwd"), &start));
        assert!(!page_may_navigate_to(&url("about:config"), &start));
        assert!(!page_may_navigate_to(&url("ssh://example.com/"), &start));
    }

    #[test]
    fn a_file_named_on_the_command_line_can_open_only_itself() {
        let start = url("file:///tmp/page.html");
        assert!(page_may_navigate_to(&start, &start));
        assert!(!page_may_navigate_to(
            &url("file:///tmp/other.html"),
            &start
        ));
    }
}
