//! Which folder each bookmark is in, and the order that they stand in. This is a file of its own, so
//! that the bookmarks themselves are kept as before.

use std::collections::HashMap;

use crate::places::{Place, Places};
use crate::shown_text;

/// In letters.
const LONGEST_NAME: usize = 100;

struct Spot {
    /// The later ones come after the others.
    number: u64,
    /// Without a name, it's in none.
    folder: String,
}

#[derive(Default)]
pub struct Folders {
    /// By the address of the bookmark. Some may be gone by now, and older ones may not be in here.
    spots: HashMap<String, Spot>,
    next: u64,
    has_changed: bool,
    /// Another one after each change.
    pub version: u64,
}

/// All bookmarks as they stand on the bar and in its menus.
#[derive(Debug, Default, PartialEq)]
pub struct Sorted<'a> {
    /// They stand in the order of their first bookmarks, which is the one of the other browser after an
    /// import.
    pub folders: Vec<(&'a str, Vec<&'a Place>)>,
    /// Those in no folder.
    pub others: Vec<&'a Place>,
}

/// The name of a folder as it's kept.
pub fn name(text: &str) -> String {
    shown_text::clean(text, LONGEST_NAME)
}

impl Folders {
    /// Takes in what was in the file. The person can already have marked some pages by then.
    pub fn load(&mut self, pieces: &[Vec<u8>]) {
        let new = std::mem::take(self);
        let last = pieces.last().and_then(|it| postcard::from_bytes(it).ok());
        let last: Vec<(String, String)> = last.unwrap_or_default();
        for (address, folder) in last {
            self.put(&address, &folder);
        }
        self.has_changed = new.has_changed;
        self.version = new.version + 1;
        let mut new: Vec<_> = new.spots.into_iter().collect();
        new.sort_unstable_by_key(|(_, spot)| spot.number);
        for (address, spot) in new {
            self.put(&address, &spot.folder);
        }
    }

    /// Puts a bookmark at the end of this folder, unless it's in there already.
    pub fn put(&mut self, address: &str, folder: &str) {
        let folder = name(folder);
        if (self.spots.get(address)).is_some_and(|spot| spot.folder == folder) {
            return;
        }
        let number = self.next;
        self.spots.insert(address.into(), Spot { number, folder });
        self.next += 1;
        self.has_changed = true;
        self.version += 1;
    }

    /// Gives a folder another name, which can be that of another one. Without a name, its bookmarks are
    /// in none from now on. All keep their order.
    pub fn rename(&mut self, folder: &str, new: &str) {
        let new = name(new);
        for spot in self.spots.values_mut() {
            if spot.folder == folder {
                spot.folder.clone_from(&new);
            }
        }
        self.has_changed = true;
        self.version += 1;
    }

    /// The folder of a bookmark. It has no name if there is none.
    pub fn of(&self, address: &str) -> &str {
        self.spots.get(address).map_or("", |spot| &spot.folder)
    }

    /// What has to be written, if there is something new.
    pub fn write(&mut self, bookmarks: &Places) -> Option<Vec<u8>> {
        let count = self.spots.len();
        self.spots.retain(|address, _| bookmarks.has_kept(address));
        // What the person has removed mustn't stay in the file.
        self.has_changed |= self.spots.len() < count;
        if !std::mem::take(&mut self.has_changed) {
            return None;
        }
        let mut all: Vec<_> = self.spots.iter().collect();
        all.sort_unstable_by_key(|(_, spot)| spot.number);
        let all: Vec<_> = all.iter().map(|(it, spot)| (it, &spot.folder)).collect();
        Some(postcard::to_allocvec(&all).expect("this can always be written"))
    }

    pub fn sort<'a>(&'a self, bookmarks: &'a Places) -> Sorted<'a> {
        let mut all: Vec<_> = bookmarks.iter().collect();
        // Those from before there were folders come last, in the order that they were marked.
        all.sort_unstable_by_key(|place| {
            let spot = self.spots.get(&place.address);
            let number = spot.map_or(u64::MAX, |spot| spot.number);
            (number, place.time, &place.address)
        });
        let mut sorted = Sorted::default();
        let mut numbers = HashMap::new();
        for place in all {
            let folder = self.of(&place.address);
            if folder.is_empty() {
                sorted.others.push(place);
                continue;
            }
            let number = *numbers.entry(folder).or_insert(sorted.folders.len());
            if number == sorted.folders.len() {
                sorted.folders.push((folder, Vec::new()));
            }
            sorted.folders[number].1.push(place);
        }
        sorted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keep::Name;

    fn bookmarks(names: &[&str]) -> Places {
        let mut bookmarks = Places::new(Name::Bookmarks);
        for (time, name) in names.iter().enumerate() {
            bookmarks.add(Place {
                address: (*name).into(),
                time: time as u64,
                ..Place::default()
            });
        }
        bookmarks
    }

    fn sorted(folders: &Folders, bookmarks: &Places) -> Vec<(String, Vec<String>)> {
        let sorted = folders.sort(bookmarks);
        let all = sorted.folders.into_iter().chain([("", sorted.others)]);
        let addresses = |places: Vec<&Place>| places.iter().map(|it| it.address.clone()).collect();
        all.map(|(folder, places)| (folder.into(), addresses(places)))
            .collect()
    }

    fn all(expected: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
        let texts = |all: &[&str]| all.iter().map(|it| it.to_string()).collect();
        let expected = expected.iter();
        expected
            .map(|(it, all)| ((*it).into(), texts(all)))
            .collect()
    }

    #[test]
    fn bookmarks_stand_in_the_order_that_they_came_in() {
        let bookmarks = bookmarks(&["old", "older", "b", "a", "c", "d"]);
        let mut folders = Folders::default();
        for (address, folder) in [("d", ""), ("b", "News"), ("c", " \u{202e}News "), ("a", "")] {
            folders.put(address, folder);
        }
        let expected = all(&[("News", &["b", "c"]), ("", &["d", "a", "old", "older"])]);
        assert_eq!(sorted(&folders, &bookmarks), expected);
        // It keeps its place, unless it goes to another folder.
        let version = folders.version;
        folders.put("b", "News");
        assert_eq!(folders.version, version);
        folders.put("d", "News");
        assert_ne!(folders.version, version);
        let expected = all(&[("News", &["b", "c", "d"]), ("", &["a", "old", "older"])]);
        assert_eq!(sorted(&folders, &bookmarks), expected);
    }

    #[test]
    fn folders_get_other_names() {
        let bookmarks = bookmarks(&["a", "b", "c", "d"]);
        let mut folders = Folders::default();
        for (address, folder) in [("a", "News"), ("b", "Work"), ("c", "News"), ("d", "")] {
            folders.put(address, folder);
        }
        folders.write(&bookmarks);
        let version = folders.version;
        folders.rename("News", " Read\u{202e} ");
        assert_ne!(folders.version, version);
        assert!(folders.write(&bookmarks).is_some());
        let expected = all(&[("Read", &["a", "c"]), ("Work", &["b"]), ("", &["d"])]);
        assert_eq!(sorted(&folders, &bookmarks), expected);
        folders.rename("Work", "Read");
        let expected = all(&[("Read", &["a", "b", "c"]), ("", &["d"])]);
        assert_eq!(sorted(&folders, &bookmarks), expected);
        folders.rename("Read", "");
        let expected = all(&[("", &["a", "b", "c", "d"])]);
        assert_eq!(sorted(&folders, &bookmarks), expected);
    }

    #[test]
    fn folders_outlive_the_browser() {
        let mut bookmarks = bookmarks(&["a", "b", "c"]);
        let mut folders = Folders::default();
        folders.load(&[]);
        assert_eq!(folders.write(&bookmarks), None);
        for (address, folder) in [("c", "Work"), ("a", "Work"), ("b", "Work")] {
            folders.put(address, folder);
        }
        bookmarks.remove("a");
        let kept = folders.write(&bookmarks).unwrap();
        assert_eq!(folders.write(&bookmarks), None);
        bookmarks.remove("c");
        assert!(folders.write(&bookmarks).unwrap().len() < kept.len());
        bookmarks.add(Place {
            address: "c".into(),
            time: 2,
            ..Place::default()
        });

        // This one was faster than the disk.
        let mut folders = Folders::default();
        folders.put("c", "Home");
        folders.load(&[b"damaged".to_vec(), kept]);
        assert_eq!((folders.of("a"), folders.of("b")), ("", "Work"));
        let expected = all(&[("Work", &["b"]), ("Home", &["c"]), ("", &[])]);
        assert_eq!(sorted(&folders, &bookmarks), expected);
        assert!(folders.write(&bookmarks).is_some());

        let mut folders = Folders::default();
        folders.load(&[b"damaged".to_vec()]);
        assert_eq!(sorted(&folders, &bookmarks), all(&[("", &["b", "c"])]));
    }
}
