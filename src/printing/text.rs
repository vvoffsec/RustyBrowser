//! The text that lies over the picture of a sheet in a PDF. Nothing of it can be seen, but programs can
//! find, select and read it.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use servo_constellation_traits::PrintedWord;

use super::{DENSITY, POINTS, Sheet, zlib};

/// A font of this kind knows so many letters.
const LETTERS: usize = 256;
/// How wide each letter is, and how far it goes below its line, for a height of one.
const WIDTH: f32 = 0.5;
const BELOW: f32 = 0.2;

/// Keeps the words on this sheet, which begins after `seen` rows of its picture. Before, their places are
/// in pixels of CSS, and then in points from its corner.
pub fn place(words: &mut Vec<PrintedWord>, scale: f32, seen: usize, width: usize, height: usize) {
    words.retain_mut(|(word, place)| {
        let [left, top, right, bottom] = place.map(|it| it * scale);
        let (top, bottom) = (top - seen as f32, bottom - seen as f32);
        let is_inside = |start: f32, end: f32, size: usize| {
            let middle = (start + end) / 2.0;
            // Anything else isn't a number, or has no size.
            (0.01..1e5).contains(&(end - start)) && (0.0..size as f32).contains(&middle)
        };
        *place = [left, top, right, bottom].map(|it| it * POINTS / DENSITY);
        !word.is_empty() && is_inside(left, right, width) && is_inside(top, bottom, height)
    });
}

/// All letters in a document, each one once and in order.
pub struct Letters(Vec<char>);

impl Letters {
    pub fn of(sheets: &[Sheet]) -> Self {
        let words = sheets.iter().flat_map(|sheet| &sheet.words);
        let letters: BTreeSet<_> = words.flat_map(|(word, _)| word.chars()).collect();
        Self(letters.into_iter().collect())
    }

    /// Writes these words on a page whose picture begins here.
    pub fn show(&self, words: &[PrintedWord], left: f32, top: f32) -> String {
        // Letters without a shape and without a colour.
        let mut content = String::from("\nBT 3 Tr\n");
        for (word, [start, above, end, below]) in words {
            let size = below - above;
            let stretch = (end - start) / (word.chars().count() as f32 * WIDTH * size) * 100.0;
            let (x, y) = (left + start, top - below + BELOW * size);
            // Writing into memory can't fail.
            let _ = write!(content, "{stretch:.2} Tz 1 0 0 1 {x:.2} {y:.2} Tm");
            let mut last = None;
            for letter in word.chars() {
                let number = self.0.binary_search(&letter).unwrap_or_default();
                let font = number / LETTERS;
                if last != Some(font) {
                    let end = if last.is_some() { "> Tj" } else { "" };
                    let _ = write!(content, "{end} /F{font} {size:.2} Tf <");
                    last = Some(font);
                }
                let _ = write!(content, "{:02X}", number % LETTERS);
            }
            content += if last.is_some() { "> Tj\n" } else { "\n" };
        }
        content + "ET"
    }

    /// The parts of the PDF with the fonts. The first one has this number, and names the others.
    pub fn fonts(&self, first: usize) -> Vec<(String, Option<Vec<u8>>)> {
        let fonts = self.0.chunks(LETTERS);
        let shape = first + 1;
        let names: String = (0..fonts.len())
            .map(|font| format!("/F{font} {} 0 R ", shape + 1 + 2 * font))
            .collect();
        let empty = "500 0 d0";
        let mut parts = vec![
            (format!("<< {names}>>"), None),
            (format!("<< /Length {} >>", empty.len()), Some(empty.into())),
        ];
        for (number, letters) in fonts.enumerate() {
            let last = letters.len() - 1;
            let meanings = shape + 2 + 2 * number;
            let [mut names, mut shapes, mut widths] = [const { String::new() }; 3];
            for code in 0..=last {
                names += &format!("/g{code} ");
                shapes += &format!("/g{code} {shape} 0 R ");
                widths += "500 ";
            }
            parts.push((
                format!(
                    "<< /Type /Font /Subtype /Type3 /FontBBox [0 -200 500 800] /FontMatrix [0.001 0 0 \
                     0.001 0 0] /FirstChar 0 /LastChar {last} /Widths [ {widths}] /Encoding << /Type \
                     /Encoding /Differences [ 0 {names}] >> /CharProcs << {shapes}>> /Resources << >> \
                     /ToUnicode {meanings} 0 R >>"
                ),
                None,
            ));
            let map = zlib(map(letters).as_bytes());
            parts.push((
                format!("<< /Filter /FlateDecode /Length {} >>", map.len()),
                Some(map),
            ));
        }
        parts
    }
}

/// Says which letters the codes of a font stand for.
fn map(letters: &[char]) -> String {
    let mut map = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry \
         (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 \
         def\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n",
    );
    let letters: Vec<_> = letters.iter().enumerate().collect();
    // No block may have more.
    for block in letters.chunks(100) {
        let _ = writeln!(map, "{} beginbfchar", block.len());
        for (code, letter) in block {
            let _ = write!(map, "<{code:02X}> <");
            for unit in letter.encode_utf16(&mut [0; 2]) {
                let _ = write!(map, "{unit:04X}");
            }
            map += ">\n";
        }
        map += "endbfchar\n";
    }
    map + "endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_words_on_the_sheet_stay() {
        let word = |name: &str, place| (name.to_owned(), place);
        let mut words = vec![
            word("above", [0.0, 0.0, 10.0, 10.0]),
            word("here", [0.0, 10.0, 10.0, 20.0]),
            word("", [0.0, 10.0, 10.0, 20.0]),
            word("below", [0.0, 30.0, 10.0, 40.0]),
            word("beside", [90.0, 10.0, 130.0, 20.0]),
            word("nowhere", [0.0, f32::NAN, 10.0, 20.0]),
            word("turned", [10.0, 10.0, 0.0, 20.0]),
        ];
        place(&mut words, DENSITY / POINTS, 42, 417, 42);
        let [(name, [left, top, ..])] = &words[..] else {
            panic!("{words:?}");
        };
        assert_eq!((name.as_str(), *left), ("here", 0.0));
        assert!(top.abs() < 0.1, "{top}");
    }

    #[test]
    fn letters_get_numbers_and_fonts() {
        // The space is the first one of the first font, and the smile the only one of the second.
        let letters: Vec<char> = (' '..).take(LETTERS).chain(['\u{1F600}']).collect();
        let letters = Letters(letters);
        let word = ("! \u{1F600}".to_owned(), [0.0, 0.0, 30.0, 10.0]);
        let shown = letters.show(&[word], 5.0, 100.0);
        let wanted = "200.00 Tz 1 0 0 1 5.00 92.00 Tm /F0 10.00 Tf <0100> Tj /F1 10.00 Tf <00> Tj";
        assert!(shown.contains(wanted), "{shown}");
        assert_eq!(letters.fonts(7).len(), 6);
        assert!(map(&letters.0[LETTERS..]).contains("1 beginbfchar\n<00> <D83DDE00>\n"));
    }
}
