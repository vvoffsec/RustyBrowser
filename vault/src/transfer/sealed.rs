//! The encrypted file that moves everything, passkeys too, to another RustyBrowser.
//!
//! It holds [`MAGIC`], the version of the format, a random salt, and the encrypted contents. The key
//! comes from the salt and a code that is made for this one file.

use std::collections::HashMap;
use std::path::Path;

use zeroize::Zeroizing;

use super::{FileId, all_there, create, fingerprint, leave_out_unreadable, to_bytes};
use crate::model::{Contents, Entry, Item, ItemId};
use crate::secret::{Key, decode};
use crate::{Error, Result, crypto, files};

const MAGIC: &[u8; 7] = b"RB-MOVE";
const VERSION: u8 = b'2';
const SALT_SIZE: usize = 32;
const HEADER_SIZE: usize = MAGIC.len() + 1 + SALT_SIZE;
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
    let plain = to_bytes(contents);
    if plain.len() > MOST_BYTES - STEP {
        return Err(Error::Refused("there is too much to move in one file"));
    }
    let mut data = [&MAGIC[..], &[VERSION], &salt].concat();
    let sealed = crypto::seal_padded(&key(&salt), &data, &plain, STEP);
    data.extend_from_slice(&sealed);
    create(path, &data)
}

/// Reads what [`write_sealed`] wrote. Fails with [`Error::WrongKey`] if the code is wrong or the
/// file was changed: there is no telling which. The number is for
/// [`Report::unreadable_addresses`], and the id for [`super::delete_file`].
pub fn read_sealed(
    path: &Path,
    key: impl FnOnce(&[u8]) -> Key,
) -> Result<(Contents, usize, FileId)> {
    let data = files::read(path, (HEADER_SIZE + MOST_BYTES + crypto::OVERHEAD) as u64)?;
    let (header, sealed) = data
        .split_at_checked(HEADER_SIZE)
        .ok_or(Error::Damaged("the file is cut off"))?;
    let salt = match header.strip_prefix(MAGIC) {
        Some([VERSION, salt @ ..]) => salt,
        Some(_) => return Err(Error::Unsupported("a file from another version")),
        None => return Err(Error::Damaged("this isn't a file from RustyBrowser")),
    };
    let plain = crypto::open_padded(&key(salt), header, sealed)?;
    let mut contents: Contents =
        decode(plain.reveal()).ok_or(Error::Damaged("unreadable contents"))?;
    let mut left_out = 0;
    for entry in &mut contents.items {
        if let Item::Login(login) = &mut entry.item {
            left_out += leave_out_unreadable(&mut login.addresses);
        }
    }
    Ok((contents, left_out, FileId::of(&data)))
}

/// How the items of a file were found in the new vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub same_id: usize,
    /// Under another id, but with exactly the same contents.
    pub new_id: usize,
    /// Addresses that were left out because nobody can say where they lead: see [`read_sealed`].
    pub unreadable_addresses: usize,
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
        unreadable_addresses: 0,
    })
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};

    use proptest::prelude::*;

    use super::super::delete_file;
    use super::*;
    use crate::model::{Address, Algorithm, Login, Matching, Passkey};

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
            let (read, left_out, file) = read_sealed(&path, key(&[1; 32])).unwrap();
            assert_eq!((read, left_out), (contents, 0));
            delete_file(&path, &file).unwrap();
        }
        assert!(matches!(
            read_sealed(&folder.path().join("missing"), key(&[1; 32])),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn leaves_out_addresses_that_cannot_be_read() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        let Item::Login(mut login) = login("a", "1") else {
            panic!("not a login");
        };
        let address = |url: &str, matching| Address {
            url: url.into(),
            matching,
        };
        login.addresses.extend([
            address("androidapp://a.b", Matching::WholeSite),
            // Without this one, the login would fit more websites than before.
            address("http://example.org\t", Matching::Never),
        ]);
        let expected = contents(vec![Item::Login(login.clone())]);
        let bad = address("http://exam\tple.org/", Matching::WholeSite);
        login.addresses.push(bad);
        let mut sent = expected.clone();
        sent.items[0].item = Item::Login(login);
        write_sealed(&path, &sent, key(&[1; 32])).unwrap();
        let (read, left_out, _) = read_sealed(&path, key(&[1; 32])).unwrap();
        assert_eq!((read, left_out), (expected, 1));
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
    fn writes_nothing_that_could_not_be_read_again() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        let contents = contents(vec![login(&"a".repeat(MOST_BYTES - STEP), "1")]);
        let result = write_sealed(&path, &contents, key(&[1; 32]));
        assert!(matches!(result, Err(Error::Refused(_))));
        assert!(!path.exists());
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
    fn verifies_by_id_or_contents() {
        let sealed = some();
        let report = |same_id, new_id| Report {
            same_id,
            new_id,
            unreadable_addresses: 0,
        };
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

    #[test]
    fn files_of_other_versions_are_recognized() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        write_sealed(&path, &contents(vec![]), key(&[1; 32])).unwrap();
        let mut data = fs::read(&path).unwrap();
        data[MAGIC.len()] = b'1';
        fs::write(&path, data).unwrap();
        let result = read_sealed(&path, key(&[1; 32]));
        assert!(matches!(result, Err(Error::Unsupported(_))));
    }

    proptest! {
        #[test]
        fn random_files_never_panic(data: Vec<u8>, with_magic: bool) {
            let file = tempfile::NamedTempFile::new().unwrap();
            let magic = if with_magic { &MAGIC[..] } else { b"" };
            fs::write(file.path(), [magic, &data].concat()).unwrap();
            prop_assert!(read_sealed(file.path(), key(&[1; 32])).is_err());
        }
    }
}
