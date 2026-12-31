//! Reads the bookmarks that another browser has exported. All of them can write the same kind of file,
//! which once was Netscape's: a list of links as HTML. The person chooses it, but it can come from
//! anywhere, so nothing in it is taken for granted.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use url::Url;

use crate::folders;
use crate::places::{LONGEST_ADDRESS, LONGEST_TITLE, MOST, Place};

/// In bytes. The icons of the websites are in there too.
const LARGEST: u64 = 128 * 1024 * 1024;
/// An entity such as `&quot;` isn't longer.
const LONGEST_ENTITY: usize = 10;
/// In letters, with the space around it.
const LONGEST_TEXT: usize = 50 * LONGEST_TITLE;
/// How many folders can be inside each other. Deeper ones count as the last of these.
const DEEPEST: usize = 50;
/// Where bookmarks go that the other browser doesn't show on its bar.
const OTHERS: &str = "Other bookmarks";

/// What was in the file.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    /// Each with the name of its folder, or an empty one for the bar.
    pub places: Vec<(Place, String)>,
    /// How many links lead to something that can't be a bookmark here, such as a script.
    pub others: usize,
}

pub fn read(path: &Path, now: u64) -> io::Result<Found> {
    // Others can have no end, or wait for somebody forever.
    if !fs::metadata(path)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = File::open(path)?.take(LARGEST + 1);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LARGEST {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(find(&String::from_utf8_lossy(&bytes), now))
}

fn find(html: &str, now: u64) -> Found {
    let mut found = Vec::new();
    let mut others = 0;
    // The folders that the next link is in. Each has the names of those around it, and none for the
    // bar. Nothing is outside of all.
    let mut open: Vec<Option<String>> = Vec::new();
    let mut too_deep = 0;
    let mut heading = None;
    let mut has_bar = false;
    let mut rest = html;
    while let Some((_, tag)) = rest.split_once('<') {
        if found.len() + others == MOST {
            break;
        }
        let end = tag.find(|letter: char| letter.is_ascii_whitespace() || "<>".contains(letter));
        let (name, inside) = tag.split_at(end.unwrap_or(tag.len()));
        rest = inside;
        let around = open.last().cloned().flatten();
        match &*name.to_ascii_lowercase() {
            "dl" if open.len() == DEEPEST => too_deep += 1,
            // The first one has no heading, and is no folder.
            "dl" => open.push(heading.take().or(around)),
            "/dl" if too_deep > 0 => too_deep -= 1,
            "/dl" => {
                open.pop();
            }
            "h3" => {
                let mut is_bar = false;
                while let Some((name, value)) = attribute(&mut rest) {
                    is_bar |= name.eq_ignore_ascii_case("personal_toolbar_folder")
                        && value.eq_ignore_ascii_case("true");
                }
                has_bar |= is_bar;
                let name = text(rest);
                heading = match around {
                    _ if is_bar => Some(String::new()),
                    around if name.is_empty() => around,
                    Some(around) if !around.is_empty() => {
                        Some(folders::name(&format!("{around} / {name}")))
                    }
                    _ => Some(folders::name(&name)),
                };
            }
            "a" => {
                let (mut address, mut time) = (None, None);
                while let Some((name, value)) = attribute(&mut rest) {
                    if name.eq_ignore_ascii_case("href") {
                        address = Some(value);
                    } else if name.eq_ignore_ascii_case("add_date") {
                        time = value.parse().ok();
                    }
                }
                let Some(address) = address else { continue };
                let is_short = address.len() <= LONGEST_ENTITY * LONGEST_ADDRESS;
                let address = is_short.then(|| Url::parse(&decode(address)).ok());
                // A website can't open files either, and anybody can have written this one.
                let is_website = |address: &Url| matches!(address.scheme(), "http" | "https");
                let place = address.flatten().filter(is_website).and_then(|address| {
                    // Safari doesn't say when it was, and others can be wrong.
                    let time = time.unwrap_or(now).min(now);
                    Place::imported(&address, &text(rest), time)
                });
                match place {
                    Some(place) => found.push((place, around)),
                    None => others += 1,
                }
            }
            _ => {}
        }
    }
    let outside = if has_bar { OTHERS } else { "" };
    let places = found.into_iter();
    let places = places.map(|(place, folder)| (place, folder.unwrap_or_else(|| outside.into())));
    Found {
        places: places.collect(),
        others,
    }
}

/// What stands after a tag, whose attributes are read already. Tags in a name are written as entities,
/// so the next one ends it.
fn text(rest: &str) -> String {
    let text = rest.trim_start().strip_prefix('>').unwrap_or(rest);
    let text = text.split('<').next().unwrap_or("");
    let text: String = text.chars().take(LONGEST_TEXT).collect();
    let words: Vec<_> = text.split_whitespace().collect();
    decode(&words.join(" "))
}

/// Takes the next name and value of a tag from what is left of the file. Nothing at the tag's end. If
/// the file ends first, nothing is left: looking for the same end again after each tag would take
/// forever.
fn attribute<'a>(rest: &mut &'a str) -> Option<(&'a str, &'a str)> {
    let tag = std::mem::take(rest).trim_start();
    let end = tag.find(|letter: char| letter.is_ascii_whitespace() || "<=>".contains(letter))?;
    let (name, after) = tag.split_at(end);
    let Some(value) = after.trim_start().strip_prefix('=') else {
        *rest = after;
        return (!name.is_empty()).then_some((name, ""));
    };
    let value = value.trim_start();
    for quote in ['"', '\''] {
        if let Some(value) = value.strip_prefix(quote) {
            let (value, after) = value.split_once(quote)?;
            *rest = after;
            return Some((name, value));
        }
    }
    let end = value.find(|letter: char| letter.is_ascii_whitespace() || letter == '>')?;
    let (value, after) = value.split_at(end);
    *rest = after;
    Some((name, value))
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

fn count(count: usize) -> String {
    match count {
        1 => "1 bookmark".into(),
        count => format!("{count} bookmarks"),
    }
}

/// Tells the person how many of the bookmarks from files are gone.
pub fn removed(number: usize) -> String {
    format!("Removed {}.", count(number))
}

/// Tells the person what came of it. `added` is how many of them are new, and `is_full` whether there
/// is no room for more.
pub fn result(found: &Found, added: usize, is_full: bool) -> String {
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
            .map(|(place, _)| (place.address, place.title, place.time))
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
    <DT><A HREF="file:///a">File</A>
    <DT><A HREF="file://server/a">File elsewhere</A>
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
        assert_eq!(find(html, NOW).others, 4);
    }

    /// Anybody can have written the file, and looking for the same end after each tag takes forever.
    #[test]
    fn a_file_without_ends_is_read_quickly() {
        let start = std::time::Instant::now();
        for part in ["<a", "<a\n", "<a b='\"", "<h3 b=\"", "<a b=<a"] {
            let html = "<a href=https://one.example>One</a>".to_owned() + &part.repeat(1 << 20);
            assert_eq!(links(&html).len(), 1, "{part}");
        }
        assert!(start.elapsed().as_secs() < 30);
    }

    #[test]
    fn bookmarks_keep_their_folders() {
        let folders = |html: &str| {
            let found = find(html, NOW).places.into_iter();
            let found = found.map(|(place, folder)| format!("{} {folder}", place.title));
            found.collect::<Vec<_>>()
        };
        let file = |bar: &str| {
            let link = |name| format!("<DT><A HREF=\"https://{name}.example\">{name}</A>\n");
            let folder = |name: &str, contents: &str| {
                format!("<DT><H3 ADD_DATE=\"1\"{name}</H3>\n<DL><p>\n{contents}</DL><p>\n")
            };
            let work = folder(">R&amp;D", &link("c"));
            let work = folder(">Work", &[link("b"), work, link("d")].concat());
            let own = folder(bar, &[link("a"), work, link("e")].concat());
            format!(
                "<H1>All</H1><DL><p>\n{own}{}{}</DL><p>",
                link("f"),
                folder(">", &link("g"))
            )
        };
        assert_eq!(
            folders(&file(" PERSONAL_TOOLBAR_FOLDER=\"true\">Bar")),
            [
                "a ",
                "b Work",
                "c Work / R&D",
                "d Work",
                "e ",
                "f Other bookmarks",
                "g Other bookmarks"
            ]
        );
        // Safari doesn't say which one is the bar.
        assert_eq!(
            folders(&file(">Bar"))[..6],
            [
                "a Bar",
                "b Bar / Work",
                "c Bar / Work / R&D",
                "d Bar / Work",
                "e Bar",
                "f "
            ]
        );
        let deep = "<h3>a</h3><dl>".repeat(DEEPEST + 9);
        let link = "<a href=https://a.example>b</a>";
        let html = [
            &*deep,
            link,
            &"</dl>".repeat(10),
            link,
            &"</dl>".repeat(99),
            link,
        ]
        .concat();
        let found = folders(&html);
        assert!(found[0].len() > found[1].len() || found[0].ends_with('…'));
        assert_eq!(found[2], "b ");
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

    /// None of them may take much memory or time.
    #[test]
    fn a_file_can_hold_too_much() {
        let link = "<a href=https://a.example>b</a>";
        assert_eq!(links(&link.repeat(MOST + 1)).len(), MOST);
        let long = "a&amp;".repeat(LONGEST_TEXT);
        let html = format!("<a href='https://a.example/{long}'>b</a>{link}<a href=//a>b</a>");
        let found = find(&html, NOW);
        assert_eq!((found.places.len(), found.others), (1, 2));
        // This would take minutes if each of them looked through all others.
        assert_eq!(links(&"<a".repeat(LONGEST_TEXT * 500)).len(), 0);
        let html = format!("<a href=https://a.example>{}{long}</a>", " ".repeat(99));
        assert_eq!(links(&html)[0].1.len(), LONGEST_TITLE);
    }

    #[test]
    fn the_person_hears_what_came_of_it() {
        let found = |places, others| Found {
            places: vec![Default::default(); places],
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
