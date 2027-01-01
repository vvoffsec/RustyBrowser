//! Google's lists of dangerous websites. They have the first four bytes of a SHA-256 for each entry,
//! so an address that isn't in them is surely unknown to Google, and one that is may still be fine.
//! <https://developers.google.com/safe-browsing/reference/Local.Database>

use std::fs;
use std::io;
use std::path::Path;

use aws_lc_rs::digest::{Context, SHA256, digest};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Deserializer};

/// What computers need. The other lists are about programs for Android.
pub const NAMES: [&str; 3] = ["se-4b", "mw-4b", "uws-4b"];

/// How many entries a list may have. It takes four bytes of memory for each. Google leaves out the
/// others, so this has to be more than it has, which was 2.3 million at the start of 2027.
pub const MOST: usize = 1 << 23;

const LENGTH_OF_CHECKSUM: usize = 32;

#[derive(Clone, Default, Debug, PartialEq)]
pub struct List {
    /// Only Google knows what it means. If it's empty, Google sends a whole new list.
    pub version: Vec<u8>,
    /// Sorted.
    entries: Vec<u32>,
}

/// What changes in a list, as Google sends it.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Update {
    pub name: String,
    #[serde(deserialize_with = "bytes")]
    version: Vec<u8>,
    partial_update: bool,
    additions_four_bytes: Option<Numbers>,
    /// The places of entries in the sorted list.
    compressed_removals: Option<Numbers>,
    /// It's missing if nothing has changed.
    #[serde(deserialize_with = "bytes")]
    sha256_checksum: Vec<u8>,
    /// Such as `1800s`.
    pub minimum_wait_duration: String,
}

/// Sorted numbers. The first is as it is, and the others are the steps to the next one, in a
/// Golomb-Rice code.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Numbers {
    first_value: u32,
    rice_parameter: u32,
    entries_count: usize,
    #[serde(deserialize_with = "bytes")]
    encoded_data: Vec<u8>,
}

pub fn bytes<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(from)?;
    BASE64_STANDARD
        .decode(text)
        .map_err(serde::de::Error::custom)
}

impl Numbers {
    fn read(&self) -> Option<Vec<u32>> {
        if self.entries_count >= MOST || self.rice_parameter > 31 {
            return None;
        }
        // The first bit is the lowest one of the first byte.
        let mut bits =
            (self.encoded_data.iter()).flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1));
        let mut number = self.first_value;
        let mut numbers = Vec::with_capacity(self.entries_count + 1);
        numbers.push(number);
        for _ in 0..self.entries_count {
            let mut step = 0_u32;
            while bits.next()? == 1 {
                step = step.checked_add(1 << self.rice_parameter)?;
            }
            for bit in 0..self.rice_parameter {
                step |= u32::from(bits.next()?) << bit;
            }
            number = number.checked_add(step)?;
            numbers.push(number);
        }
        Some(numbers)
    }
}

impl List {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether an entry begins like this SHA-256.
    pub fn has(&self, start: u32) -> bool {
        self.entries.binary_search(&start).is_ok()
    }

    /// If this fails, only a whole new list helps.
    pub fn change(&mut self, update: Update) -> Result<(), &'static str> {
        match self.changed(update) {
            Ok(list) => *self = list,
            Err(error) => {
                // What is there still counts, but the next one has to be whole.
                self.version.clear();
                return Err(error);
            }
        }
        Ok(())
    }

    fn changed(&self, update: Update) -> Result<Self, &'static str> {
        let read = |numbers: Option<Numbers>| match numbers {
            Some(numbers) => numbers.read().ok_or("an update has wrong numbers"),
            None => Ok(Vec::new()),
        };
        let removed = read(update.compressed_removals)?;
        let added = read(update.additions_four_bytes)?;
        let mut entries = if update.partial_update {
            self.entries.clone()
        } else {
            Vec::new()
        };
        if !removed.is_empty() {
            let mut removed = removed.into_iter().map(|place| place as usize).peekable();
            let mut place = 0;
            entries.retain(|_| {
                let is_kept = removed.next_if_eq(&place).is_none();
                place += 1;
                is_kept
            });
        }
        entries.extend(added);
        // It's nearly sorted already, and this is quick then.
        entries.sort();
        if entries.len() > MOST {
            return Err("a list is too long");
        }
        let has_checksum = !update.sha256_checksum.is_empty();
        if has_checksum && checksum(&entries)[..] != update.sha256_checksum {
            return Err("a list doesn't have its checksum");
        }
        Ok(Self {
            version: update.version,
            entries,
        })
    }

    pub fn read(path: &Path) -> Option<Self> {
        let file = fs::read(path).ok()?;
        let (sum, rest) = file.split_at_checked(LENGTH_OF_CHECKSUM)?;
        if digest(&SHA256, rest).as_ref() != sum {
            return None;
        }
        let (length, rest) = rest.split_first_chunk()?;
        let (version, entries) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        let (entries, _) = entries.as_chunks();
        Some(Self {
            version: version.into(),
            entries: entries.iter().map(|it| u32::from_be_bytes(*it)).collect(),
        })
    }

    /// Other windows can read it at the same time.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let mut file = vec![0; LENGTH_OF_CHECKSUM];
        file.extend((self.version.len() as u32).to_be_bytes());
        file.extend(&self.version);
        file.extend(self.entries.iter().flat_map(|it| it.to_be_bytes()));
        let sum = digest(&SHA256, &file[LENGTH_OF_CHECKSUM..]);
        file[..LENGTH_OF_CHECKSUM].copy_from_slice(sum.as_ref());
        let new = path.with_extension(std::process::id().to_string());
        let written = fs::write(&new, file).and_then(|()| fs::rename(&new, path));
        if written.is_err() {
            // A piece of it would take the room that is missing.
            let _ = fs::remove_file(new);
        }
        written
    }
}

fn checksum(entries: &[u32]) -> [u8; LENGTH_OF_CHECKSUM] {
    let mut context = Context::new(&SHA256);
    for entry in entries {
        context.update(&entry.to_be_bytes());
    }
    let sum = context.finish();
    sum.as_ref().try_into().expect("a SHA-256 is that long")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The example of Google's page.
    const THREE: [u32; 3] = [0x1d32_c508, 0x291b_c542, 0xf7a5_02e5];

    fn three() -> serde_json::Value {
        let data = [0x74, 0x00, 0xd2, 0x97, 0x1b, 0xed, 0x49, 0x74, 0x00];
        json!({
            "firstValue": 489866504,
            "riceParameter": 30,
            "entriesCount": 2,
            "encodedData": BASE64_STANDARD.encode(data),
        })
    }

    fn update(text: serde_json::Value) -> Update {
        serde_json::from_value(text).unwrap()
    }

    fn sum(entries: &[u32]) -> String {
        BASE64_STANDARD.encode(checksum(entries))
    }

    #[test]
    fn updates_change_a_list() {
        let mut list = List::default();
        list.change(update(json!({
            "name": "se-4b",
            "version": "AQI=",
            "additionsFourBytes": three(),
            "sha256Checksum": sum(&THREE),
            "minimumWaitDuration": "1800s",
        })))
        .unwrap();
        assert_eq!(
            (&list.version[..], &list.entries[..]),
            (&[1, 2][..], &THREE[..])
        );
        assert!(list.has(0x291b_c542) && !list.has(0x291b_c543));

        // The second one goes, and 7 comes.
        let change = |sum: String| {
            update(json!({
                "version": "Aw==",
                "partialUpdate": true,
                "additionsFourBytes": { "firstValue": 7 },
                "compressedRemovals": { "firstValue": 1 },
                "sha256Checksum": sum,
            }))
        };
        let expected = [7, THREE[0], THREE[2]];
        list.change(change(sum(&expected))).unwrap();
        assert_eq!(list.entries, expected);

        // Nothing is new.
        list.change(update(json!({ "version": "Aw==", "partialUpdate": true })))
            .unwrap();
        assert_eq!(list.entries, expected);
        // The old one still warns until a whole new one comes.
        assert!(list.change(change(sum(&THREE))).is_err());
        assert_eq!((list.version.len(), &list.entries[..]), (0, &expected[..]));
    }

    #[test]
    fn damaged_numbers_are_refused() {
        let read = |field: &str, value: serde_json::Value| {
            let mut numbers = three();
            numbers[field] = value;
            serde_json::from_value::<Numbers>(numbers).unwrap().read()
        };
        assert_eq!(read("entriesCount", json!(2)), Some(THREE.into()));
        assert_eq!(read("entriesCount", json!(9)), None);
        assert_eq!(read("entriesCount", json!(MOST)), None);
        assert_eq!(read("riceParameter", json!(32)), None);
        assert_eq!(read("firstValue", json!(u32::MAX)), None);
        assert_eq!(read("encodedData", json!("////////")), None);
    }

    #[test]
    fn a_list_comes_back_from_the_disk() {
        let path = std::env::temp_dir().join(format!("rustybrowser-list-{}", std::process::id()));
        let list = List {
            version: vec![1, 2, 3],
            entries: THREE.into(),
        };
        list.write(&path).unwrap();
        assert_eq!(List::read(&path), Some(list));
        let mut file = fs::read(&path).unwrap();
        *file.last_mut().unwrap() ^= 1;
        fs::write(&path, file).unwrap();
        assert_eq!(List::read(&path), None);
        fs::remove_file(path).unwrap();
    }
}
