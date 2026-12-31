//! What Google calls an address in its lists.
//! <https://developers.google.com/safe-browsing/reference/URLs.and.Hashing>

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use net_traits::pub_domains::reg_suffix;
use url::{Host, Url};

/// How many shorter forms of a server's name, and of a path, are looked for.
const MOST_SHORTER: usize = 4;

/// The names that an address, or a part of its website, can have in the lists. There are 30 at most.
pub fn names(url: &Url) -> BTreeSet<String> {
    let path = clean_path(&unescape(url.path().as_bytes()));
    let mut paths = BTreeSet::from([path.clone()]);
    if let Some(query) = url.query() {
        paths.insert(format!("{path}?{}", escape(&unescape(query.as_bytes()))));
    }
    let folders = path.match_indices('/').take(MOST_SHORTER);
    paths.extend(folders.map(|(end, _)| path[..=end].to_owned()));

    let mut names = BTreeSet::new();
    for host in hosts(url) {
        names.extend(paths.iter().map(|path| format!("{host}{path}")));
    }
    names
}

fn hosts(url: &Url) -> BTreeSet<String> {
    let name = match url.host() {
        None => return BTreeSet::new(),
        Some(Host::Ipv4(address)) => return [address.to_string()].into(),
        Some(Host::Ipv6(address)) => {
            let old = older_address(address).map(|address| address.to_string());
            return [old.unwrap_or_else(|| format!("[{address}]"))].into();
        }
        Some(Host::Domain(name)) => name,
    };
    let parts: Vec<_> = name.split('.').filter(|part| !part.is_empty()).collect();
    let name = parts.join(".");
    let shortest = reg_suffix(&name);
    let longer = name[..name.len() - shortest.len()].rmatch_indices('.');
    // The dot right in front of the shortest one is where that begins.
    let shorter = longer.map(|(dot, _)| name[dot + 1..].to_owned());
    let mut hosts: BTreeSet<_> = shorter.take(MOST_SHORTER).collect();
    hosts.insert(name);
    hosts
}

/// The IPv4 address that some IPv6 addresses stand for.
fn older_address(address: Ipv6Addr) -> Option<Ipv4Addr> {
    address.to_ipv4_mapped().or_else(|| {
        let [0x64, 0xff9b, 0, 0, 0, 0, high, low] = address.segments() else {
            return None;
        };
        Some(Ipv4Addr::from_bits(u32::from(high) << 16 | u32::from(low)))
    })
}

/// Without `.` and `..`, and without empty folders.
fn clean_path(path: &[u8]) -> String {
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut is_folder = true;
    for part in path.split(|byte| *byte == b'/') {
        is_folder = matches!(part, b"" | b"." | b"..");
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let mut clean = String::from("/");
    clean.push_str(&escape(&parts.join(&b'/')));
    if is_folder && !parts.is_empty() {
        clean.push('/');
    }
    clean
}

/// Until nothing is escaped any more, also not twice.
fn unescape(text: &[u8]) -> Vec<u8> {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let mut plain = Vec::with_capacity(text.len());
    for byte in text {
        plain.push(*byte);
        // What comes out can be the end of another one.
        while let [.., b'%', high, low] = plain[..]
            && let (Some(high), Some(low)) = (digit(high), digit(low))
        {
            plain.truncate(plain.len() - 3);
            plain.push((high * 16 + low) as u8);
        }
    }
    plain
}

fn escape(text: &[u8]) -> String {
    let mut escaped = String::with_capacity(text.len());
    for byte in text {
        match byte {
            ..=32 | 127.. | b'#' | b'%' => escaped.push_str(&format!("%{byte:02X}")),
            _ => escaped.push(char::from(*byte)),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(url: &str, expected: &[&str]) {
        let names = names(&Url::parse(url).unwrap());
        let expected = expected.iter().map(|name| name.to_string());
        assert_eq!(names, expected.collect(), "{url}");
    }

    /// The examples of Google's page.
    #[test]
    fn an_address_has_the_names_that_google_gives_it() {
        check(
            "http://a.b.com/1/2.html?param=1",
            &[
                "a.b.com/1/2.html?param=1",
                "a.b.com/1/2.html",
                "a.b.com/",
                "a.b.com/1/",
                "b.com/1/2.html?param=1",
                "b.com/1/2.html",
                "b.com/",
                "b.com/1/",
            ],
        );
        check(
            "http://a.b.c.d.e.f.com/1.html",
            &[
                "a.b.c.d.e.f.com/1.html",
                "a.b.c.d.e.f.com/",
                "c.d.e.f.com/1.html",
                "c.d.e.f.com/",
                "d.e.f.com/1.html",
                "d.e.f.com/",
                "e.f.com/1.html",
                "e.f.com/",
                "f.com/1.html",
                "f.com/",
            ],
        );
        check("http://1.2.3.4/1/", &["1.2.3.4/1/", "1.2.3.4/"]);
        check(
            "http://example.co.uk/1",
            &["example.co.uk/1", "example.co.uk/"],
        );
    }

    #[test]
    fn the_same_place_has_the_same_names() {
        for url in [
            "http://user:word@EVIL.example:81/a%2562/#end",
            "https://.evil..example./a%25%36%32/",
            "https://evil.example/x/..//./%61b/",
            "https://evil.example/x/%2e%2e/%2561%62%2f",
        ] {
            check(url, &["evil.example/ab/", "evil.example/"]);
        }
        for url in [
            "http://0x7f.1/",
            "http://[::ffff:127.0.0.1]/",
            "http://[64:ff9b::7f00:1]",
        ] {
            check(url, &["127.0.0.1/"]);
        }
        check("http://[2001:0db8:0::1]/", &["[2001:db8::1]/"]);
        check(
            "http://a.example/%25%23 ü?",
            &[
                "a.example/%25%23%20%C3%BC",
                "a.example/%25%23%20%C3%BC?",
                "a.example/",
            ],
        );
    }

    #[test]
    fn an_address_has_no_more_than_30_names() {
        let url = "http://a.b.c.d.e.f.g.example/1/2/3/4/5/6.html?query";
        assert_eq!(names(&Url::parse(url).unwrap()).len(), 30);
    }
}
