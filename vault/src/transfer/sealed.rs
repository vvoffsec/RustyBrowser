//! The encrypted file that moves everything, passkeys too, to another RustyBrowser.
//!
//! It holds [`MAGIC`], a random salt, and the encrypted contents. The key comes from the salt and
//! a code that is made for this one file.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

use zeroize::Zeroizing;

use super::{FileId, Fingerprint, all_there, fingerprint, sync_folder_of, to_bytes};
use crate::model::{Contents, Entry, ItemId};
use crate::secret::Key;
use crate::{Error, Result, crypto, files};

/// The number at the end is the version of the format.
const MAGIC: &[u8; 8] = b"RB-MOVE1";
const SALT_SIZE: usize = 32;
const HEADER_SIZE: usize = MAGIC.len() + SALT_SIZE;
/// The size is rounded up to this, which is thousands of items, so that it doesn't tell how many
/// there are.
const STEP: usize = 1024 * 1024;
const MOST_BYTES: usize = 64 * STEP;

/// Writes everything to a new file. `key` gets the salt, and turns it and the code into the key:
/// `write_sealed(path, &contents, |salt| code.key(salt))`.
pub fn write_sealed(
    path: &Path,
    contents: &Contents,
    key: impl FnOnce(&[u8]) -> Key,
) -> Result<()> {
    let salt: [u8; SALT_SIZE] = crypto::random_array();
    let plain = to_bytes(&(contents, &*fingerprints(contents)));
    if plain.len() > MOST_BYTES - STEP {
        return Err(Error::Refused("there is too much to move in one file"));
    }
    let mut data = [&MAGIC[..], &salt].concat();
    let sealed = crypto::seal_padded(&key(&salt), &data, &plain, STEP);
    data.extend_from_slice(&sealed);
    create(path, &data)
}

/// Reads what [`write_sealed`] wrote. Fails with [`Error::WrongKey`] if the code is wrong or the
/// file was changed: there is no telling which. The id is for [`super::delete_file`].
pub fn read_sealed(path: &Path, key: impl FnOnce(&[u8]) -> Key) -> Result<(Contents, FileId)> {
    let data = files::read(path, (HEADER_SIZE + MOST_BYTES + crypto::OVERHEAD) as u64)?;
    let (header, sealed) = data
        .split_at_checked(HEADER_SIZE)
        .ok_or(Error::Damaged("the file is cut off"))?;
    let salt = header
        .strip_prefix(MAGIC)
        .ok_or(Error::Damaged("this isn't a file from RustyBrowser"))?;
    let contents = unpack(crypto::open_padded(&key(salt), header, sealed)?.reveal())?;
    Ok((contents, FileId::of(&data)))
}

fn unpack(plain: &[u8]) -> Result<Contents> {
    let ((contents, expected), rest): ((Contents, Zeroizing<Vec<Fingerprint>>), &[u8]) =
        postcard::take_from_bytes(plain).map_err(|_| Error::Damaged("unreadable contents"))?;
    if !rest.is_empty() || fingerprints(&contents) != expected {
        return Err(Error::Damaged(
            "the contents don't match their fingerprints",
        ));
    }
    Ok(contents)
}

/// One for each item, in the same order, so this gives their number too.
fn fingerprints(contents: &Contents) -> Zeroizing<Vec<Fingerprint>> {
    let items = contents.items.iter();
    Zeroizing::new(items.map(|entry| fingerprint(&entry.item)).collect())
}

/// How the items of a file were found in the new vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub same_id: usize,
    /// Under another id, but with exactly the same contents.
    pub new_id: usize,
}

/// Makes sure that every item from the file is in the new vault, unchanged. Only then may the file
/// be deleted. `stored` has to be read back from the new vault, not from memory.
///
/// An item that the new vault had already may have another time of its last change there.
pub fn verify(sealed: &Contents, stored: &Contents) -> Result<Report> {
    let mut there: HashMap<ItemId, _> = stored
        .items
        .iter()
        .map(|entry| (entry.id, &entry.item))
        .collect();
    if there.len() != stored.items.len() {
        return Err(Error::Damaged("two items have the same id"));
    }
    let mut moved = Zeroizing::new(Vec::with_capacity(sealed.items.len()));
    for Entry { id, item, .. } in &sealed.items {
        if there.get(id) == Some(&item) {
            // So that it doesn't count for a second item too.
            there.remove(id);
        } else {
            moved.push(fingerprint(item));
        }
    }
    let new_id = moved.len();
    let left = there.values().map(fingerprint).collect();
    if !all_there(moved, Zeroizing::new(left)) {
        return Err(Error::Damaged("not every item arrived"));
    }
    Ok(Report {
        same_id: sealed.items.len() - new_id,
        new_id,
    })
}

/// Writes a file that didn't exist before, and checks it.
fn create(path: &Path, data: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => Error::Refused("there is already a file with this name"),
        _ => error.into(),
    })?;
    let written = file.write_all(data).and_then(|()| file.sync_all());
    drop(file);
    let result = written.map_err(Error::from).and_then(|()| {
        if *files::read(path, data.len() as u64)? != *data {
            return Err(Error::Damaged("the disk didn't keep what was written"));
        }
        sync_folder_of(path)
    });
    if result.is_err() {
        // It's encrypted, so there is nothing to overwrite.
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::super::delete_file;
    use super::*;
    use crate::model::{Address, Algorithm, Item, Login, Matching, Passkey};

    fn login(name: &str, password: &str) -> Item {
        Item::Login(Login {
            name: name.into(),
            addresses: vec![Address {
                url: "https://example.com/".into(),
                matching: Matching::ExactHost,
            }],
            approved_sites: vec!["example.org".into()],
            username: "me, \"myself\"\n🦀".into(),
            password: password.into(),
            note: "line\r\nline".into(),
            previous: vec![],
        })
    }

    fn passkey() -> Item {
        Item::Passkey(Passkey {
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle: vec![1, 2, 3],
            user_name: "me".into(),
            user_display_name: "Me".into(),
            credential_id: vec![9; 32],
            algorithm: Algorithm::MlDsa65,
            private_key: (&[7; 32][..]).into(),
        })
    }

    fn contents(items: Vec<Item>) -> Contents {
        Contents {
            made: 1_800_000_000,
            items: items.into_iter().map(Entry::new).collect(),
            ..Contents::default()
        }
    }

    fn some() -> Contents {
        let long = "🔑,\"\n".repeat(50_000);
        contents(vec![login("a", "1"), passkey(), login("long", &long)])
    }

    /// Stands in for the code of 12 words.
    fn key(code: &[u8; 32]) -> impl Fn(&[u8]) -> Key + use<> {
        let code = *code;
        move |salt| Key::take(&mut code.clone()).combine(salt, "test")
    }

    #[test]
    fn moves_everything() {
        let folder = tempfile::tempdir().unwrap();
        for (name, contents) in [("some", some()), ("none", contents(vec![]))] {
            let path = folder.path().join(name);
            write_sealed(&path, &contents, key(&[1; 32])).unwrap();
            assert!(matches!(
                read_sealed(&path, key(&[2; 32])),
                Err(Error::WrongKey)
            ));
            let (read, file) = read_sealed(&path, key(&[1; 32])).unwrap();
            assert_eq!(read, contents);
            delete_file(&path, &file).unwrap();
        }
        assert!(matches!(
            read_sealed(&folder.path().join("missing"), key(&[1; 32])),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn never_replaces_a_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        fs::write(&path, "mine").unwrap();
        assert!(matches!(
            write_sealed(&path, &some(), key(&[1; 32])),
            Err(Error::Refused(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"mine");
    }

    #[test]
    fn hides_how_much_there_is() {
        let folder = tempfile::tempdir().unwrap();
        let sizes = [0, 1, 500].map(|count| {
            let path = folder.path().join(count.to_string());
            let items = (0..count).map(|_| login("a", "b")).collect();
            write_sealed(&path, &contents(items), key(&[1; 32])).unwrap();
            fs::metadata(path).unwrap().len()
        });
        assert_eq!(sizes[0], sizes[1]);
        assert_eq!(sizes[0], sizes[2]);
    }

    #[test]
    fn notices_every_kind_of_damage() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        write_sealed(&path, &some(), key(&[1; 32])).unwrap();
        let good = fs::read(&path).unwrap();
        let fails = |data: &[u8]| {
            fs::write(&path, data).unwrap();
            assert!(read_sealed(&path, key(&[1; 32])).is_err());
        };
        let last = good.len() - 1;
        // The header, the start of the encrypted part, the middle, the padding and the tag.
        for place in (0..HEADER_SIZE + 20).chain([last / 2, last - 20, last]) {
            let mut changed = good.clone();
            changed[place] ^= 1;
            fails(&changed);
        }
        for size in (0..HEADER_SIZE + crypto::OVERHEAD + 6).chain([last / 2, last]) {
            fails(&good[..size]);
        }
        fails(&[&good[..], b"x"].concat());
        // Not read at all, however large it is.
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        // Windows takes the space for all of it.
        let size = if cfg!(windows) {
            MOST_BYTES * 2
        } else {
            1 << 40
        };
        file.set_len(size as u64).unwrap();
        assert!(matches!(
            read_sealed(&path, key(&[1; 32])),
            Err(Error::Damaged(_))
        ));
    }

    #[test]
    fn contents_have_to_match_their_fingerprints() {
        let contents = some();
        let good = fingerprints(&contents);
        assert!(unpack(&to_bytes(&(&contents, &*good))).is_ok());
        assert!(unpack(&to_bytes(&(&contents, &good[1..]))).is_err());
        let mut changed = good.clone();
        changed[1][0] ^= 1;
        assert!(unpack(&to_bytes(&(&contents, &*changed))).is_err());
        assert!(unpack(&to_bytes(&(&contents, &*good, 0_u8))).is_err());
    }

    #[test]
    fn verifies_by_id_or_contents() {
        let sealed = some();
        let report = |same_id, new_id| Report { same_id, new_id };
        assert_eq!(verify(&sealed, &sealed).unwrap(), report(3, 0));

        let mut stored = sealed.clone();
        stored.items.push(Entry::new(login("other", "x")));
        stored.items[1].id = ItemId::random();
        assert_eq!(verify(&sealed, &stored).unwrap(), report(2, 1));

        for place in 0..sealed.items.len() {
            let mut stored = sealed.clone();
            stored.items.remove(place);
            assert!(verify(&sealed, &stored).is_err());
        }
        let mut stored = sealed.clone();
        stored.items[0].item = login("a", "2");
        assert!(verify(&sealed, &stored).is_err());
        let mut stored = sealed.clone();
        if let Item::Passkey(passkey) = &mut stored.items[1].item {
            passkey.private_key = (&[8; 32][..]).into();
        }
        assert!(verify(&sealed, &stored).is_err());
    }

    #[test]
    fn one_item_does_not_count_for_two() {
        let sealed = contents(vec![login("a", "1"), login("a", "1")]);
        let mut stored = sealed.clone();
        assert!(verify(&sealed, &stored).is_ok());
        stored.items.pop();
        assert!(verify(&sealed, &stored).is_err());
        // Neither does one that is listed twice.
        stored.items.push(stored.items[0].clone());
        assert!(verify(&sealed, &stored).is_err());
    }

    proptest! {
        #[test]
        fn random_contents_never_panic(data: Vec<u8>) {
            let _ = unpack(&data);
        }

        #[test]
        fn damaged_contents_are_noticed(place: prop::sample::Index, change in 1..=255_u8) {
            let contents = contents(vec![login("a", "1"), passkey()]);
            let mut plain = to_bytes(&(&contents, &*fingerprints(&contents)));
            let place = place.index(plain.len());
            plain[place] ^= change;
            // The fingerprints cover the items. Ids and times only have the encryption.
            if let Ok(read) = unpack(&plain) {
                prop_assert_eq!(fingerprints(&read), fingerprints(&contents));
            }
            prop_assert!(unpack(&plain[..place]).is_err());
        }

        #[test]
        fn random_files_never_panic(data: Vec<u8>, with_magic: bool) {
            let file = tempfile::NamedTempFile::new().unwrap();
            let magic = if with_magic { &MAGIC[..] } else { b"" };
            fs::write(file.path(), [magic, &data].concat()).unwrap();
            prop_assert!(read_sealed(file.path(), key(&[1; 32])).is_err());
        }
    }
}
