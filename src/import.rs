//! Reads the bookmarks that another browser has exported. All of them can write the same kind of file,
//! which once was Netscape's: a list of links as HTML. The person chooses it, but it can come from
//! anywhere, so nothing in it is taken for granted.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use url::Url;

use crate::places::Place;

/// In bytes. The icons of the websites are in there too.
const LARGEST: u64 = 128 * 1024 * 1024;
/// An entity such as `&quot;` isn't longer.
const LONGEST_ENTITY: usize = 10;

/// What was in the file.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    pub places: Vec<Place>,
    /// How many links lead to something that can't be a bookmark here, such as a script.
    pub others: usize,
}

pub fn read(path: &Path, now: u64) -> io::Result<Found> {
    let mut file = File::open(path)?.take(LARGEST + 1);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LARGEST {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(find(&String::from_utf8_lossy(&bytes), now))
}

fn find(html: &str, now: u64) -> Found {
    let mut found = Found::default();
    let mut rest = html;
    while let Some((_, tag)) = rest.split_once('<') {
        rest = tag;
        let Some(link) = tag.strip_prefix(['a', 'A']) else {
            continue;
        };
        if !link.starts_with(|letter: char| letter.is_ascii_whitespace()) {
            continue;
        }
        let (mut address, mut time) = (None, None);
        rest = link;
        while let Some((name, value, after)) = attribute(rest) {
            rest = after;
            if name.eq_ignore_ascii_case("href") {
                address = Some(value);
            } else if name.eq_ignore_ascii_case("add_date") {
                time = value.parse().ok();
            }
        }
        // The tags in a name are written as entities, so the next one ends it.
        let title = rest.trim_start().strip_prefix('>').unwrap_or(rest);
        let title = title.split('<').next().unwrap_or("");
        let Some(address) = address else { continue };
        let place = Url::parse(&decode(address)).ok().and_then(|address| {
            let title: Vec<_> = title.split_whitespace().collect();
            // Safari doesn't say when it was, and others can be wrong.
            let time = time.unwrap_or(now).min(now);
            Place::marked(&address, &decode(&title.join(" ")), time)
        });
        match place {
            Some(place) => found.places.push(place),
            None => found.others += 1,
        }
    }
    found
}

/// The next name and value in a tag, and what comes after them. Nothing at its end.
fn attribute(tag: &str) -> Option<(&str, &str, &str)> {
    let tag = tag.trim_start();
    let end = tag.find(|letter: char| letter.is_ascii_whitespace() || "=>".contains(letter))?;
    let (name, rest) = tag.split_at(end);
    let Some(value) = rest.trim_start().strip_prefix('=') else {
        return (!name.is_empty()).then_some((name, "", rest));
    };
    let value = value.trim_start();
    for quote in ['"', '\''] {
        if let Some(value) = value.strip_prefix(quote) {
            let (value, rest) = value.split_once(quote)?;
            return Some((name, value, rest));
        }
    }
    let end = value.find(|letter: char| letter.is_ascii_whitespace() || letter == '>')?;
    let (value, rest) = value.split_at(end);
    Some((name, value, rest))
}

/// Puts letters in the place of the entities that browsers write.
fn decode(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('&') {
        decoded.push_str(before);
        let end = after.bytes().take(LONGEST_ENTITY).position(|it| it == b';');
        let letter = end.and_then(|end| entity(&after[..end]));
        decoded.push(letter.unwrap_or('&'));
        rest = match (letter, end) {
            (Some(_), Some(end)) => &after[end + 1..],
            _ => after,
        };
    }
    decoded + rest
}

fn entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let number = name.strip_prefix('#')?;
            let number = match number.strip_prefix(['x', 'X']) {
                Some(number) => u32::from_str_radix(number, 16),
                None => number.parse(),
            };
            char::from_u32(number.ok()?)?
        }
    })
}

/// Tells the person what came of it. `added` is how many of them are new, and `is_full` whether there
/// is no room for more.
pub fn result(found: &Found, added: usize, is_full: bool) -> String {
    let count = |count: usize| match count {
        1 => "1 bookmark".into(),
        count => format!("{count} bookmarks"),
    };
    if found.places.is_empty() {
        return "There are no bookmarks in this file.".into();
    }
    let mut text = match added {
        0 if is_full => "Nothing was added.".into(),
        0 => "You have all of these bookmarks already.".into(),
        added => format!("Added {}.", count(added)),
    };
    if is_full {
        text += " There is no room for more.";
    }
    if found.others > 0 {
        text += &format!(" {} can't be opened here.", count(found.others));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn links(html: &str) -> Vec<(String, String, u64)> {
        let found = find(html, NOW).places.into_iter();
        found
            .map(|place| (place.address, place.title, place.time))
            .collect()
    }

    fn link(address: &str, title: &str, time: u64) -> (String, String, u64) {
        (address.into(), title.into(), time)
    }

    /// As Chrome, Firefox and Safari write it.
    #[test]
    fn bookmarks_of_other_browsers_are_found() {
        let html = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<!-- This is an automatically generated file. -->
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><H3 ADD_DATE="1700000000" PERSONAL_TOOLBAR_FOLDER="true">Bar &amp; more</H3>
    <DL><p>
        <DT><A HREF="https://one.example/?a=1&amp;b=2" ADD_DATE="1700000001" ICON="data:image/png;base64,iVBORw0K>/x+a=">One &lt;b&gt; &amp;amp; &#39;two&#39; &quot;ü&quot;</A>
        <DT><A HREF="https://two.example/" ADD_DATE="1700000002" LAST_MODIFIED="0" SHORTCUTURL="t" TAGS="a,b">Two
            lines</A>
        <DD>What it's about, with an <a>
    </DL><p>
    <DT><A HREF="javascript:alert(1)" ADD_DATE="1700000003">Script</A>
    <DT><A HREF="place:sort=8&amp;maxResults=10" ADD_DATE="1700000004">Most visited</A>
    <DT><A HREF="https://three.example">Three</A>
</DL><p>
"#;
        assert_eq!(
            links(html),
            [
                link(
                    "https://one.example/?a=1&b=2",
                    r#"One <b> &amp; 'two' "ü""#,
                    1_700_000_001
                ),
                link("https://two.example/", "Two lines", 1_700_000_002),
                link("https://three.example/", "Three", NOW),
            ]
        );
        assert_eq!(find(html, NOW).others, 2);
    }

    #[test]
    fn a_file_with_mistakes_is_read_as_far_as_it_goes() {
        let one = |title, time| vec![link("https://a.example/", title, time)];
        for (html, expected) in [
            ("", vec![]),
            ("<", vec![]),
            ("<a", vec![]),
            ("<a ", vec![]),
            ("<a =", vec![]),
            ("<a href", vec![]),
            ("<a href=", vec![]),
            ("<a href=\"https://a.example", vec![]),
            ("<abbr href=https://a.example>", vec![]),
            ("<a name=b>c</a>", vec![]),
            ("<a href=https://a.example>", one("", NOW)),
            ("<a b href = 'https://a.example' >&b &#0; &#xD800;&", {
                one("&b \0 &#xD800;&", NOW)
            }),
            // The clock was wrong, or it counts something else than seconds.
            (
                "<a href=https://a.example add_date=1700000000000000>",
                one("", NOW),
            ),
            ("<a add_date=-1 href=https://a.example>ü", one("ü", NOW)),
            ("<a href=https://me:secret@a.example>", one("", NOW)),
            ("<a href=https://a.example>&üüüüüüü;", {
                one("&üüüüüüü;", NOW)
            }),
        ] {
            assert_eq!(links(html), expected, "{html}");
        }
    }

    #[test]
    fn the_person_hears_what_came_of_it() {
        let found = |places, others| Found {
            places: vec![Place::default(); places],
            others,
        };
        for (found, added, is_full, expected) in [
            (
                found(0, 3),
                0,
                false,
                "There are no bookmarks in this file.",
            ),
            (
                found(2, 0),
                0,
                true,
                "Nothing was added. There is no room for more.",
            ),
            (
                found(2, 0),
                0,
                false,
                "You have all of these bookmarks already.",
            ),
            (
                found(2, 1),
                1,
                false,
                "Added 1 bookmark. 1 bookmark can't be opened here.",
            ),
            (found(5, 0), 5, false, "Added 5 bookmarks."),
        ] {
            assert_eq!(result(&found, added, is_full), expected);
        }
    }
}
