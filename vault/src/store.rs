//! The vault file, which holds the passwords and passkeys.
//!
//! | Part             | Size         |                                                        |
//! |------------------|--------------|--------------------------------------------------------|
//! | magic, version   | 8            |                                                        |
//! | salt             | 16           |                                                        |
//! | password cost    | 12           | three little-endian numbers                            |
//! | root key         | 60           | encrypted by the unlock key, with all above as context |
//! | checksum         | 32           | SHA-256 of all above                                   |
//! | size of the list | 4            | little-endian                                          |
//! | list             |              | encrypted by the `items` key, with the first 128 bytes |
//! |                  |              | as context                                             |
//! | items            | in the list  | in the order of the list, with nothing in between      |
//!
//! Only the list says which items there are, how large they are, and the hash of each one. So an
//! item that was swapped, removed, added, repeated or replaced by an older version is noticed
//! when the vault is loaded. The list also belongs to one start of a file, which is new with each
//! master password. So nothing from before a new password fits what came after it.
//!
//! A complete older file can't be told from the real one here. It opens with the password that was
//! right when it was made. That is why a new recovery code always needs a new password: otherwise
//! an older file could bring back the old code, and the person would type the right password.
//!
//! The checksum protects nothing from an attacker. It tells a damaged file from a wrong password.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use icu_normalizer::ComposingNormalizerBorrowed;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::backup::MOST_CODES;
use crate::crypto::{self, OVERHEAD, PasswordCost};
use crate::model::{About, Contents, Entry, History, Item, ItemId, Summary, now};
use crate::secret::{self, KEY_SIZE, Key, SecretString};
use crate::{Error, Result, files};

const MAGIC: &[u8; 7] = b"RBVAULT";
const VERSION: u8 = 2;
const WRAPPED_KEY: usize = KEY_SIZE + OVERHEAD;
/// The magic, version, salt and cost.
const SETTINGS: usize = 8 + 16 + 12;
const HEADER: usize = SETTINGS + WRAPPED_KEY + 32;
/// The start of the file. It's another one for each master password, and stays the same otherwise.
pub type Header = [u8; HEADER];

/// Sizes are rounded up to a multiple of this, so that they say little about the contents.
const STEP: usize = 256;
const MOST_IN_ITEM: usize = 1024 * 1024;
/// Room for tens of thousands of items.
pub(crate) const MOST_IN_FILE: usize = 64 * 1024 * 1024;
/// Where saving stops, unless the file gets no larger. The rest is for what a restored vault or a new
/// recovery code needs, as those must always work, and it all has to fit into a file for another
/// computer.
pub(crate) const MOST_SAVED: usize = MOST_IN_FILE - 1024 * 1024;
/// No more fit into a file, however small they are.
const MOST_ITEMS: usize = MOST_IN_FILE / (WRAPPED_KEY + STEP + OVERHEAD);
const FULL: Error = Error::Refused("the vault is full");
/// Otherwise no backup of the vault could be read.
const TOO_MANY_CODES: Error = Error::Refused("there were too many recovery codes before this one");

const ROOT_KEY: &[u8] = b"rustybrowser vault: root key\0";
const LIST: &[u8] = b"rustybrowser vault: list\0";
const BACKUP_KEY: &[u8] = b"rustybrowser vault: backup key";
const ITEM_KEY: &[u8] = b"rustybrowser vault: item key\0";
const ITEM: &[u8] = b"rustybrowser vault: item\0";

/// What an unlocked vault needs. The root key that they come from is never kept.
#[derive(Debug, PartialEq)]
pub struct Keys {
    pub items: Key,
    pub sign_ins: Key,
}

impl Keys {
    fn new(root: &Key) -> Self {
        Self {
            items: root.derive("rustybrowser vault: items"),
            sign_ins: root.derive("rustybrowser vault: sign-ins"),
        }
    }
}

/// An unlocked vault. Items and the backup key stay encrypted in memory until they're asked for,
/// but the summaries don't, so drop it to lock the vault.
pub struct Store {
    path: PathBuf,
    header: Header,
    list: List,
    /// The encrypted items, in the order of the list.
    items: Vec<Vec<u8>>,
    /// The hash of the file as this store last saw it.
    on_disk: [u8; 32],
}

#[derive(Clone, Serialize, Deserialize)]
struct List {
    /// Encrypted once more, so that it isn't in memory whenever the vault is unlocked.
    backup_key: Vec<u8>,
    /// The backup keys before it, encrypted like it. After a crash they tell which backups should
    /// be gone, because an old code opens them.
    replaced_backup_keys: Vec<Vec<u8>>,
    history: History,
    /// When this vault was made, in seconds since 1970.
    made: u64,
    /// Vaults that were set aside have to be deleted. This stays true if a crash comes first.
    old_vaults_must_go: bool,
    summaries: Vec<Summary>,
    /// In the same order as the summaries.
    seals: Vec<Seal>,
}

/// What an encrypted item must look like.
#[derive(Clone, Serialize, Deserialize)]
struct Seal {
    /// Goes up when the item changes.
    version: u64,
    size: u32,
    hash: [u8; 32],
}

/// Makes a new vault with these contents, which may be empty.
pub fn create(
    path: &Path,
    password: &SecretString,
    device: &Key,
    cost: PasswordCost,
    backup_key: &Key,
    contents: &Contents,
) -> Result<(Store, Keys)> {
    match fs::symlink_metadata(path) {
        Ok(_) => return Err(Error::Refused("there is a vault already")),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if contents.items.len() > MOST_ITEMS {
        return Err(FULL);
    }
    if contents.replaced_backup_keys.len() > MOST_CODES {
        return Err(TOO_MANY_CODES);
    }
    let root = Key::random();
    let keys = Keys::new(&root);
    let mut store = Store {
        path: path.to_owned(),
        header: seal_root(&root, password, device, cost)?,
        list: List {
            backup_key: crypto::seal(&keys.items, BACKUP_KEY, backup_key.bytes()),
            replaced_backup_keys: (contents.replaced_backup_keys.iter())
                .map(|replaced| crypto::seal(&keys.items, BACKUP_KEY, replaced.reveal()))
                .collect(),
            history: contents.history.clone(),
            made: now(),
            old_vaults_must_go: false,
            summaries: Vec::new(),
            seals: Vec::new(),
        },
        items: Vec::new(),
        on_disk: [0; 32],
    };
    for entry in &contents.items {
        store.set(None, entry.id, &entry.item, entry.changed, &keys.items)?;
    }
    store.write(&keys.items, files::limit(MOST_IN_FILE), |written| {
        check_new(written, password, device, &keys, backup_key, contents)
    })?;
    Ok((store, keys))
}

/// Opens a new file as the person will, with the password, and compares everything. The file that
/// it replaces must stay until then.
fn check_new(
    written: &[u8],
    password: &SecretString,
    device: &Key,
    keys: &Keys,
    backup_key: &Key,
    expected: &Contents,
) -> Result<()> {
    if open_keys(written, password, device)? == *keys {
        let store = Store::parse(Path::new(""), written, &keys.items)?;
        let found = Contents {
            made: expected.made,
            ..store.contents(&keys.items)?
        };
        if store.backup_key(&keys.items)? == *backup_key && found == *expected {
            return Ok(());
        }
    }
    Err(Error::Damaged("the new vault file isn't right"))
}

/// Works out the keys. Slow on purpose.
///
/// Damage to the items is only noticed by [`Store::load`].
pub fn unlock(path: &Path, password: &SecretString, device: &Key) -> Result<Keys> {
    open_keys(&read(path)?, password, device)
}

/// The whole file. Whoever needs more than one thing from it reads it only once, as another program may
/// exchange it at any moment.
pub fn read(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    files::read(path, MOST_IN_FILE as u64)
}

pub fn header(file: &[u8]) -> Result<&Header> {
    Ok(split_header(file)?.0)
}

/// Like [`unlock`]. Also checks that the list belongs to this start of the file. Otherwise an older start
/// would bring back an older password, which could then open the sign-ins.
pub fn open_keys(file: &[u8], password: &SecretString, device: &Key) -> Result<Keys> {
    let keys = Keys::new(&open_root(header(file)?, password, device)?);
    split_list(file, &keys.items)?;
    Ok(keys)
}

/// Changes the master password of the vault that was in `file`, and returns what to use from now on.
/// Whatever is at `path` by now is replaced, as another program may have exchanged it. A [`Store`] that
/// is still open refuses to write afterwards.
///
/// Refused if the new password is the same as the old one, because every older file would then
/// still open.
///
/// Without a new backup key, all keys stay the same. Someone who has an old copy of the file, the
/// old password and the device secret can then read new versions too, and all backups. With one
/// they can't, because everything is encrypted again under new keys. The saved sign-ins still need
/// the old key after that: see [`crate::sign_ins::SignIns::change_key`].
pub fn change_password(
    path: &Path,
    file: &[u8],
    old: &SecretString,
    new: &SecretString,
    device: &Key,
    cost: PasswordCost,
    new_backup_key: Option<&Key>,
) -> Result<(Store, Keys)> {
    let root = open_root(header(file)?, old, device)?;
    if normalized(old) == normalized(new) {
        return Err(Error::Refused("the new master password is the old one"));
    }
    let keys = Keys::new(&root);
    let mut store = Store::parse(path, file, &keys.items)?;
    let Some(new_backup_key) = new_backup_key else {
        store.header = seal_root(&root, new, device, cost)?;
        store.write(&keys.items, files::limit(MOST_IN_FILE), |written| {
            if open_keys(written, new, device)? != keys {
                return Err(Error::Damaged("the new vault file isn't right"));
            }
            Ok(())
        })?;
        return Ok((store, keys));
    };
    drop(root);
    store.replace_backup_key(new_backup_key, &keys.items)?;
    // In the same write, because an old password that leaked opens the old vaults.
    store.list.old_vaults_must_go = true;
    let contents = store.contents(&keys.items)?;
    let new_root = Key::random();
    let new_keys = Keys::new(&new_root);
    store.header = seal_root(&new_root, new, device, cost)?;
    let list = &mut store.list;
    for sealed in (list.replaced_backup_keys.iter_mut()).chain([&mut list.backup_key]) {
        let backup_key = open_key(&keys.items, BACKUP_KEY, sealed)?;
        *sealed = crypto::seal(&new_keys.items, BACKUP_KEY, backup_key.bytes());
    }
    for (place, entry) in contents.items.iter().enumerate() {
        store.seal_item(place, &entry.item, &new_keys.items)?;
    }
    store.write(&new_keys.items, files::limit(MOST_IN_FILE), |written| {
        check_new(written, new, device, &new_keys, new_backup_key, &contents)
    })?;
    Ok((store, new_keys))
}

impl Store {
    pub fn load(path: &Path, items: &Key) -> Result<Self> {
        Self::parse(path, &read(path)?, items)
    }

    pub fn parse(path: &Path, file: &[u8], key: &Key) -> Result<Self> {
        let (header, list, mut rest) = split_list(file, key)?;
        let mut items = Vec::with_capacity(list.seals.len());
        for seal in &list.seals {
            let item = take(&mut rest, seal.size as usize)?;
            if crypto::sha256(item) != seal.hash {
                return Err(Error::Damaged("an item isn't the one in the list"));
            }
            items.push(item.to_vec());
        }
        if !rest.is_empty() {
            return Err(Error::Damaged("there is more than the list says"));
        }
        Ok(Self {
            path: path.to_owned(),
            header: *header,
            list,
            items,
            on_disk: crypto::sha256(file),
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn list(&self) -> &[Summary] {
        &self.list.summaries
    }

    pub fn get(&self, id: ItemId, key: &Key) -> Result<Item> {
        self.open_item(self.place(id).ok_or(Error::NotFound)?, key)
    }

    /// Everything, for a backup.
    pub fn contents(&self, key: &Key) -> Result<Contents> {
        let items = (self.list.summaries.iter().enumerate())
            .map(|(place, summary)| {
                Ok(Entry {
                    id: summary.id,
                    changed: summary.changed,
                    item: self.open_item(place, key)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Contents {
            made: now(),
            items,
            replaced_backup_keys: (self.replaced_backup_keys(key)?.iter())
                .map(|key| key.bytes().into())
                .collect(),
            history: self.list.history.clone(),
        })
    }

    /// Adds an item, or replaces the one with this id.
    pub fn put(&mut self, id: Option<ItemId>, item: &Item, key: &Key) -> Result<ItemId> {
        let place = id.map(|id| self.place(id).ok_or(Error::NotFound));
        let place = place.transpose()?;
        let id = id.unwrap_or_else(ItemId::random);
        // The clock may have been ahead when an older passkey was made, and the newest one counts.
        let older = self.list().iter().filter(|it| match (&it.about, item) {
            (About::Passkey { rp_id, .. }, Item::Passkey(new)) => *rp_id == new.rp_id,
            _ => false,
        });
        let changed = older.map(|it| it.changed).fold(now(), u64::max);
        self.change(key, |next| next.set(place, id, item, changed, key))?;
        Ok(id)
    }

    /// Adds many items in one write, such as those from another computer. Nothing here is ever
    /// replaced: an item with an id that is taken gets a renewed one, and the times of the last change
    /// tell the person which is newer. Items that are here already, under any id, are left out.
    /// Either all others are saved, or none.
    pub fn add_all(&mut self, entries: &[Entry], key: &Key) -> Result<()> {
        // Each item here only counts for one of the entries, as somebody may want two that are the
        // same. Those with the same id come first.
        let mut there: HashMap<ItemId, Item> = (self.contents(key)?.items.into_iter())
            .map(|entry| (entry.id, entry.item))
            .collect();
        let mut new: Vec<&Entry> = Vec::new();
        for entry in entries {
            if there.get(&entry.id) == Some(&entry.item) {
                there.remove(&entry.id);
            } else {
                new.push(entry);
            }
        }
        let mut others: HashMap<&Item, usize> = HashMap::new();
        for item in there.values() {
            *others.entry(item).or_default() += 1;
        }
        new.retain(|entry| match others.get_mut(&entry.item) {
            Some(left) if *left > 0 => {
                *left -= 1;
                false
            }
            _ => true,
        });
        if new.is_empty() {
            return Ok(());
        }
        // Before the work of encrypting them.
        if self.items.len() + new.len() > MOST_ITEMS {
            return Err(FULL);
        }
        let mut taken: HashSet<ItemId> = self.list().iter().map(|it| it.id).collect();
        self.change(key, |next| {
            for entry in new {
                let is_free = taken.insert(entry.id);
                let id = if is_free {
                    entry.id
                } else {
                    entry.id.renewed()
                };
                // The clock of the other computer may be wrong, and nothing is newer than now.
                next.set(None, id, &entry.item, entry.changed.min(now()), key)?;
            }
            Ok(())
        })
    }

    pub fn remove(&mut self, id: ItemId, key: &Key) -> Result<()> {
        let place = self.place(id).ok_or(Error::NotFound)?;
        self.change(key, |next| {
            next.list.summaries.remove(place);
            next.list.seals.remove(place);
            next.items.remove(place);
            Ok(())
        })
    }

    /// The key that encrypts backups.
    pub fn backup_key(&self, key: &Key) -> Result<Key> {
        open_key(key, BACKUP_KEY, &self.list.backup_key)
    }

    /// All that were used before it. No backup that this vault made with them should be left.
    pub fn replaced_backup_keys(&self, key: &Key) -> Result<Vec<Key>> {
        (self.list.replaced_backup_keys.iter())
            .map(|sealed| open_key(key, BACKUP_KEY, sealed))
            .collect()
    }

    /// Which backups are older states of this vault.
    pub fn history(&self) -> &History {
        &self.list.history
    }

    /// When this vault was made, in seconds since 1970.
    pub fn made(&self) -> u64 {
        self.list.made
    }

    /// Counts from now on, even if it can't be saved yet, such as on a full disk. Then the next change
    /// saves it too.
    pub fn set_history(&mut self, history: History, key: &Key) -> Result<()> {
        // See [`Store::change`].
        self.backup_key(key)?;
        self.list.history = history;
        self.check_file()?;
        self.write(key, files::limit(MOST_IN_FILE), |_| Ok(()))
    }

    /// The person is sure that nothing is missing after a vault was restored. Old vaults then have
    /// to go: see [`crate::setup::confirm_restore`].
    pub fn confirm_restore(&mut self, key: &Key) -> Result<()> {
        self.change(key, |next| {
            next.list.history.keeps_before = false;
            next.list.old_vaults_must_go = true;
            Ok(())
        })
    }

    /// Whether vaults that were set aside have to be deleted.
    pub fn old_vaults_must_go(&self) -> bool {
        self.list.old_vaults_must_go
    }

    pub fn old_vaults_are_gone(&mut self, key: &Key) -> Result<()> {
        self.change(key, |next| {
            next.list.old_vaults_must_go = false;
            Ok(())
        })
    }

    fn replace_backup_key(&mut self, backup_key: &Key, key: &Key) -> Result<()> {
        // Otherwise the backups that are in use would count as replaced.
        let is_used = self.backup_key(key)? == *backup_key
            || self.replaced_backup_keys(key)?.contains(backup_key);
        if is_used {
            return Err(Error::Refused("this recovery code was used before"));
        }
        if self.list.replaced_backup_keys.len() >= MOST_CODES {
            return Err(TOO_MANY_CODES);
        }
        let sealed = crypto::seal(key, BACKUP_KEY, backup_key.bytes());
        let old = std::mem::replace(&mut self.list.backup_key, sealed);
        self.list.replaced_backup_keys.push(old);
        // The old code opens them, so they go too.
        self.list.history.keeps_before = false;
        Ok(())
    }

    fn place(&self, id: ItemId) -> Option<usize> {
        (self.list.summaries.iter()).position(|summary| summary.id == id)
    }

    /// Returns the file. Refused if it isn't the one that this store last saw.
    pub fn check_file(&self) -> Result<Zeroizing<Vec<u8>>> {
        let file = read(&self.path)?;
        if crypto::sha256(&file) == self.on_disk {
            Ok(file)
        } else {
            Err(Error::Refused(
                "another program has changed the vault file, so nothing was saved or deleted. Lock the \
                 vault and unlock it again, and then try again",
            ))
        }
    }

    /// Edits a copy and saves it, so that nothing changes if any of it fails.
    fn change(&mut self, key: &Key, edit: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        // Saving with a wrong key would make the whole vault unreadable.
        self.backup_key(key)?;
        let mut next = Self {
            path: self.path.clone(),
            header: self.header,
            list: self.list.clone(),
            items: self.items.clone(),
            on_disk: self.on_disk,
        };
        edit(&mut next)?;
        // Otherwise this could bring back an old password, or lose what another vault saved.
        // A restored vault may have more already. What makes it no larger must always work.
        let size = self.check_file()?.len();
        next.write(key, files::limit(MOST_SAVED).max(size), |_| Ok(()))?;
        *self = next;
        Ok(())
    }

    /// `check` gets what was written, before it takes the place of the old file.
    fn write(
        &mut self,
        key: &Key,
        most: usize,
        check: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut file = seal_start(&self.header, &self.list, key)?;
        let size = file.len() + self.items.iter().map(Vec::len).sum::<usize>();
        if size > most {
            return Err(FULL);
        }
        file.reserve_exact(size - file.len());
        (self.items.iter()).for_each(|item| file.extend_from_slice(item));
        files::replace_checked(&self.path, &file, check)?;
        self.on_disk = crypto::sha256(&file);
        Ok(())
    }

    /// Without a place, the item is a new one.
    fn set(
        &mut self,
        place: Option<usize>,
        id: ItemId,
        item: &Item,
        changed: u64,
        key: &Key,
    ) -> Result<()> {
        let summary = Summary {
            id,
            about: item.about(),
            changed,
        };
        let place = if let Some(place) = place {
            self.list.summaries[place] = summary;
            place
        } else {
            self.list.summaries.push(summary);
            // Filled in below.
            self.list.seals.push(Seal {
                version: 0,
                size: 0,
                hash: [0; 32],
            });
            self.items.push(Vec::new());
            self.items.len() - 1
        };
        self.seal_item(place, item, key)
    }

    /// Encrypts the item at `place`, which must have its summary already, as a new version.
    fn seal_item(&mut self, place: usize, item: &Item, key: &Key) -> Result<()> {
        let plain = encode(item, MOST_IN_ITEM)?;
        self.list.seals[place].version += 1;
        let item_key = Key::random();
        let mut sealed = crypto::seal(key, &self.context(ITEM_KEY, place), item_key.bytes());
        let context = self.context(ITEM, place);
        sealed.append(&mut crypto::seal_padded(&item_key, &context, &plain, STEP));

        let seal = &mut self.list.seals[place];
        seal.size = size_field(&sealed)?;
        seal.hash = crypto::sha256(&sealed);
        self.items[place] = sealed;
        Ok(())
    }

    fn open_item(&self, place: usize, key: &Key) -> Result<Item> {
        let mut sealed = self.items[place].as_slice();
        let item_key = take(&mut sealed, WRAPPED_KEY)?;
        let item_key = open_key(key, &self.context(ITEM_KEY, place), item_key)?;
        let plain = crypto::open_padded(&item_key, &self.context(ITEM, place), sealed)?;
        decode(plain.reveal())
    }

    /// Ties an encrypted item to its id, kind and version.
    fn context(&self, what: &[u8], place: usize) -> Vec<u8> {
        let summary = &self.list.summaries[place];
        let kind = match summary.about {
            About::Login { .. } => 1,
            About::Passkey { .. } => 2,
        };
        let version = self.list.seals[place].version.to_le_bytes();
        [what, &summary.id.0, &[kind], &version].concat()
    }
}

fn unlock_key(
    password: &SecretString,
    salt: &[u8; 16],
    cost: PasswordCost,
    device: &Key,
) -> Result<Key> {
    let password_key = crypto::password_key(&normalized(password), salt, cost)?;
    Ok(password_key.combine(device.bytes(), "rustybrowser vault: unlock key"))
}

/// The same letters can be other bytes on another system, such as é in one piece, or as e and an
/// accent. This makes them the same everywhere (Unicode calls it NFKC).
pub(crate) fn normalized(password: &SecretString) -> SecretString {
    let characters =
        || ComposingNormalizerBorrowed::new_nfkc().normalize_iter(password.reveal().chars());
    // Never grows, which would leave a copy behind.
    let mut text = String::with_capacity(characters().map(char::len_utf8).sum());
    characters().for_each(|character| text.push(character));
    SecretString::new(text)
}

/// Makes the header of the file.
fn seal_root(
    root: &Key,
    password: &SecretString,
    device: &Key,
    cost: PasswordCost,
) -> Result<Header> {
    let least = PasswordCost::MINIMUM;
    if !cfg!(any(test, feature = "test-prompts"))
        && (cost.memory_kib < least.memory_kib || cost.passes < least.passes)
    {
        return Err(Error::Refused(
            "the master password would be too easy to guess",
        ));
    }
    let salt = crypto::random_array();
    let unlock_key = unlock_key(password, &salt, cost, device)?;
    let mut header = Vec::with_capacity(HEADER);
    header.extend_from_slice(MAGIC);
    header.push(VERSION);
    header.extend_from_slice(&salt);
    for number in [cost.memory_kib, cost.passes, cost.lanes] {
        header.extend_from_slice(&number.to_le_bytes());
    }
    let context = [ROOT_KEY, &header].concat();
    header.extend_from_slice(&crypto::seal(&unlock_key, &context, root.bytes()));
    header.extend_from_slice(&crypto::sha256(&header));
    Ok(header.try_into().expect("the parts have fixed sizes"))
}

/// Everything before the items.
fn seal_start(header: &Header, list: &List, key: &Key) -> Result<Vec<u8>> {
    let list = encode(list, MOST_IN_FILE)?;
    let list = crypto::seal_padded(key, &[LIST, header].concat(), &list, STEP);
    Ok([&header[..], &size_field(&list)?.to_le_bytes(), &list].concat())
}

/// Checks the start of the file, and splits it from the rest.
fn split_header(file: &[u8]) -> Result<(&Header, &[u8])> {
    match file.strip_prefix(MAGIC) {
        Some([VERSION, ..]) => {}
        Some([_, ..]) => return Err(Error::Unsupported("a vault from another version")),
        _ => return Err(Error::Damaged("this isn't a vault file")),
    }
    let (header, rest) = file
        .split_first_chunk::<HEADER>()
        .ok_or(Error::Damaged("the file is too short"))?;
    let (contents, checksum) = header.split_at(HEADER - 32);
    if crypto::sha256(contents) != checksum {
        return Err(Error::Damaged("the start of the file"));
    }
    Ok((header, rest))
}

/// The header, the list, and the items after it.
fn split_list<'a>(file: &'a [u8], key: &Key) -> Result<(&'a Header, List, &'a [u8])> {
    let (header, mut rest) = split_header(file)?;
    let size = u32::from_le_bytes(take_array(&mut rest)?);
    let list = crypto::open_padded(
        key,
        &[LIST, header].concat(),
        take(&mut rest, size as usize)?,
    )
    .map_err(|_| Error::Damaged("the list of items"))?;
    let list: List = decode(list.reveal())?;

    let ids: HashSet<ItemId> = list.summaries.iter().map(|summary| summary.id).collect();
    if ids.len() != list.summaries.len() || list.seals.len() != list.summaries.len() {
        return Err(Error::Damaged("the list of items"));
    }
    Ok((header, list, rest))
}

fn open_root(header: &Header, password: &SecretString, device: &Key) -> Result<Key> {
    let (settings, mut wrapped) = header.split_at(SETTINGS);
    let mut rest = settings;
    take(&mut rest, MAGIC.len() + 1)?;
    let salt = take_array(&mut rest)?;
    let mut number = || Ok::<_, Error>(u32::from_le_bytes(take_array(&mut rest)?));
    let cost = PasswordCost {
        memory_kib: number()?,
        passes: number()?,
        lanes: number()?,
    };
    let unlock_key = unlock_key(password, &salt, cost, device)?;
    let context = [ROOT_KEY, settings].concat();
    open_key(&unlock_key, &context, take(&mut wrapped, WRAPPED_KEY)?)
}

fn open_key(key: &Key, context: &[u8], sealed: &[u8]) -> Result<Key> {
    let plain = crypto::open(key, context, sealed)?;
    Key::from_slice(plain.reveal()).ok_or(Error::Damaged("a key has the wrong size"))
}

/// Splits the first `size` bytes off `data`.
pub(crate) fn take<'a>(data: &mut &'a [u8], size: usize) -> Result<&'a [u8]> {
    (data.split_off(..size)).ok_or(Error::Damaged("the file is too short"))
}

pub(crate) fn take_array<const SIZE: usize>(data: &mut &[u8]) -> Result<[u8; SIZE]> {
    let (array, rest) = data
        .split_first_chunk()
        .ok_or(Error::Damaged("the file is too short"))?;
    *data = rest;
    Ok(*array)
}

pub(crate) fn size_field(data: &[u8]) -> Result<u32> {
    u32::try_from(data.len()).map_err(|_| Error::Refused("this is too large"))
}

fn encode(value: &impl Serialize, most: usize) -> Result<Zeroizing<Vec<u8>>> {
    secret::encode(value, most).ok_or(Error::Refused("this is too large"))
}

fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    secret::decode(data).ok_or(Error::Damaged("the contents make no sense"))
}

#[cfg(test)]
mod saved_files;

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tempfile::TempDir;

    use std::time::Instant;

    use super::*;
    use crate::model::{Algorithm, Login, Passkey};

    const COST: PasswordCost = PasswordCost::FOR_TESTS;

    struct Vault {
        folder: TempDir,
        path: PathBuf,
        device: Key,
        keys: Keys,
        store: Store,
    }

    fn vault() -> Vault {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("vault");
        let device = Key::random();
        let (store, keys) = create(
            &path,
            &"right".into(),
            &device,
            COST,
            &Key::fill(|own| own.fill(7)),
            &Contents::default(),
        )
        .unwrap();
        Vault {
            folder,
            path,
            device,
            keys,
            store,
        }
    }

    impl Vault {
        fn unlock(&self, password: &str) -> Result<Keys> {
            unlock(&self.path, &password.into(), &self.device)
        }

        fn load(&self) -> Result<Store> {
            Store::load(&self.path, &self.keys.items)
        }

        /// What happens to someone who has the right password when this is the file.
        fn try_file(&self, file: &[u8]) -> Result<Store> {
            fs::write(&self.path, file).unwrap();
            Store::load(&self.path, &self.unlock("right")?.items)
        }

        /// Also changes the backup key, to 32 times 8, if `replace_root` is true.
        fn change_password(&self, old: &str, new: &str, replace_root: bool) -> Result<Keys> {
            let (old, new) = (old.into(), new.into());
            let key = replace_root.then(|| Key::fill(|own| own.fill(8)));
            let file = read(&self.path)?;
            change_password(
                &self.path,
                &file,
                &old,
                &new,
                &self.device,
                COST,
                key.as_ref(),
            )
            .map(|(_, keys)| keys)
        }
    }

    fn login(name: &str, password: &str) -> Item {
        Item::Login(Login {
            name: name.into(),
            username: "someone".into(),
            password: password.into(),
            ..Login::default()
        })
    }

    fn passkey() -> Item {
        Item::Passkey(Passkey {
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle: vec![1; 16],
            user_name: "someone".into(),
            user_display_name: "Some One".into(),
            credential_id: vec![2; 16],
            algorithm: Algorithm::MlDsa65,
            private_key: vec![3; 32].as_slice().into(),
        })
    }

    fn contains(file: &[u8], text: &str) -> bool {
        file.windows(text.len()).any(|part| part == text.as_bytes())
    }

    /// The file up to the items, and each item.
    fn parts(vault: &Vault) -> (Vec<u8>, Vec<Vec<u8>>) {
        let file = fs::read(&vault.path).unwrap();
        let items = vault.store.items.clone();
        let start = file.len() - items.iter().map(Vec::len).sum::<usize>();
        (file[..start].to_vec(), items)
    }

    fn is_damaged<T>(result: Result<T>) -> bool {
        matches!(result, Err(Error::Damaged(_)))
    }

    #[test]
    fn keeps_items() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let first = vault.store.put(None, &login("one", "a"), key).unwrap();
        let second = vault.store.put(None, &passkey(), key).unwrap();
        vault
            .store
            .put(Some(first), &login("one", "b"), key)
            .unwrap();

        let keys = vault.unlock("right").unwrap();
        assert_eq!(keys, vault.keys);
        let mut store = vault.load().unwrap();
        assert_eq!(store.get(first, key).unwrap(), login("one", "b"));
        assert_eq!(store.get(second, key).unwrap(), passkey());
        assert_eq!(store.list()[0].about, login("one", "").about());
        assert_eq!(store.contents(key).unwrap().items.len(), 2);

        store.remove(first, key).unwrap();
        assert!(matches!(store.get(first, key), Err(Error::NotFound)));
        assert!(matches!(store.remove(first, key), Err(Error::NotFound)));
        let again = store.put(Some(first), &passkey(), key);
        assert!(matches!(again, Err(Error::NotFound)));
        let store = vault.load().unwrap();
        let items = store.contents(key).unwrap().items;
        assert_eq!((items.len(), items[0].id), (1, second));
        assert_eq!(items[0].item, passkey());
    }

    #[test]
    fn adds_many_items_at_once() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let items: Vec<_> = (0..500)
            .map(|number| Entry {
                changed: number,
                ..Entry::new(login(&number.to_string(), "a"))
            })
            .collect();
        vault.store.add_all(&items, key).unwrap();
        // Those that are there already change nothing.
        let before = fs::read(&vault.path).unwrap();
        vault.store.add_all(&items[..10], key).unwrap();
        assert_eq!(fs::read(&vault.path).unwrap(), before);
        assert_eq!(vault.load().unwrap().contents(key).unwrap().items, items);
    }

    #[test]
    fn adding_items_never_replaces_any() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let id = vault.store.put(None, &login("one", "newer"), key).unwrap();
        let mine = vault.store.contents(key).unwrap().items.remove(0);
        let other = Entry {
            id,
            changed: 5,
            item: login("one", "older"),
        };
        // Again changes nothing, though the id is still that of another item.
        for _ in 0..2 {
            vault
                .store
                .add_all(std::slice::from_ref(&other), key)
                .unwrap();
            let items = vault.load().unwrap().contents(key).unwrap().items;
            assert_eq!(items.len(), 2);
            assert_eq!(items[0], mine);
            assert_ne!(items[1].id, id);
            assert_eq!((items[1].changed, &items[1].item), (5, &other.item));
        }
        // Two that are the same stay two, even if they have the same id.
        let twins = [other.clone(), other];
        vault.store.add_all(&twins, key).unwrap();
        assert_eq!(vault.store.list().len(), 3);
    }

    #[test]
    fn a_new_file_has_to_open_with_the_password() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let item = Entry::new(login("one", "a"));
        vault
            .store
            .add_all(std::slice::from_ref(&item), key)
            .unwrap();
        let file = fs::read(&vault.path).unwrap();
        let backup_key = Key::fill(|own| own.fill(7));
        let check = |password: &str, backup_key: &Key, contents: &Contents| {
            let password = password.into();
            check_new(
                &file,
                &password,
                &vault.device,
                &vault.keys,
                backup_key,
                contents,
            )
        };
        let right = vault.store.contents(key).unwrap();
        check("right", &backup_key, &right).unwrap();
        assert!(check("wrong", &backup_key, &right).is_err());
        assert!(check("right", &Key::random(), &right).is_err());
        assert!(check("right", &backup_key, &Contents::default()).is_err());
        let changes: [fn(&mut Contents); 5] = [
            |other| other.items[0].changed += 1,
            |other| other.history.keeps_before = true,
            |other| other.history.line[0] ^= 1,
            |other| other.history.before.push([1; 32]),
            |other| other.replaced_backup_keys.push([1; 32][..].into()),
        ];
        for change in changes {
            let mut other = right.clone();
            change(&mut other);
            assert!(check("right", &backup_key, &other).is_err());
        }
    }

    #[test]
    fn passwords_are_the_same_on_every_system() {
        for (one, other) in [
            ("caf\u{e9}", "cafe\u{301}"),
            ("\u{ac00}", "\u{1100}\u{1161}"),
            ("abc", "\u{ff41}\u{ff42}\u{ff43}"),
        ] {
            assert_eq!(normalized(&one.into()), normalized(&other.into()));
        }
        assert_eq!(normalized(&"A b".into()).reveal(), "A b");
        assert_ne!(normalized(&"e".into()), normalized(&"\u{e9}".into()));

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("vault");
        let device = Key::random();
        let (_, keys) = create(
            &path,
            &"caf\u{e9}".into(),
            &device,
            COST,
            &Key::random(),
            &Contents::default(),
        )
        .unwrap();
        assert_eq!(unlock(&path, &"cafe\u{301}".into(), &device).unwrap(), keys);
    }

    #[test]
    fn needs_the_password_and_the_device() {
        let vault = vault();
        assert!(matches!(vault.unlock("wrong"), Err(Error::WrongKey)));
        // The file on another computer, with the right password.
        let copy = vault.folder.path().join("copy");
        fs::copy(&vault.path, &copy).unwrap();
        let elsewhere = unlock(&copy, &"right".into(), &Key::random());
        assert!(matches!(elsewhere, Err(Error::WrongKey)));
        assert_eq!(
            unlock(&copy, &"right".into(), &vault.device).unwrap(),
            vault.keys
        );
        let missing = unlock(
            &vault.folder.path().join("no"),
            &"right".into(),
            &vault.device,
        );
        assert!(matches!(missing, Err(Error::NotFound)));
    }

    #[test]
    fn never_overwrites_a_vault() {
        let vault = vault();
        let before = fs::read(&vault.path).unwrap();
        let again = create(
            &vault.path,
            &"x".into(),
            &vault.device,
            COST,
            &Key::random(),
            &Contents::default(),
        );
        assert!(matches!(again, Err(Error::Refused(_))));
        assert_eq!(fs::read(&vault.path).unwrap(), before);
    }

    #[test]
    fn hides_contents_and_sizes() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let id = (vault.store).put(None, &login("Example Bank", "hunter2"), key);
        let file = fs::read(&vault.path).unwrap();
        for text in ["Example Bank", "hunter2", "someone"] {
            assert!(!contains(&file, text));
        }
        assert!(!file.windows(16).any(|part| part == id.as_ref().unwrap().0));
        let longer = login("Example Bank", "a much longer password than before");
        vault.store.put(Some(id.unwrap()), &longer, key).unwrap();
        assert_eq!(fs::read(&vault.path).unwrap().len(), file.len());
    }

    #[test]
    fn changes_the_password() {
        for replace_root in [false, true] {
            let mut vault = vault();
            let old_key = &vault.keys.items;
            let id = vault.store.put(None, &login("one", "a"), old_key).unwrap();
            let before = fs::read(&vault.path).unwrap();
            let wrong = vault.change_password("wrong", "new", replace_root);
            assert!(matches!(wrong, Err(Error::WrongKey)));
            assert_eq!(fs::read(&vault.path).unwrap(), before);

            let keys = vault.change_password("right", "new", replace_root).unwrap();
            assert_eq!(keys.items != vault.keys.items, replace_root);
            assert_eq!(keys.sign_ins != vault.keys.sign_ins, replace_root);
            assert!(matches!(vault.unlock("right"), Err(Error::WrongKey)));
            assert_eq!(vault.unlock("new").unwrap(), keys);
            assert_eq!(vault.load().is_err(), replace_root);

            // The store from before must not bring back the old password.
            let stale = vault.store.put(None, &passkey(), old_key);
            assert!(matches!(stale, Err(Error::Refused(_))));
            assert_eq!(vault.store.list().len(), 1);

            let mut store = Store::load(&vault.path, &keys.items).unwrap();
            assert_eq!(store.get(id, &keys.items).unwrap(), login("one", "a"));
            let backup_key = store.backup_key(&keys.items).unwrap();
            assert_eq!(backup_key.bytes(), [if replace_root { 8 } else { 7 }; 32]);
            let replaced = store.replaced_backup_keys(&keys.items).unwrap();
            assert_eq!(replaced.len(), usize::from(replace_root));
            assert!(replaced.iter().all(|key| key.bytes() == [7; 32]));
            store.put(None, &passkey(), &keys.items).unwrap();
            assert_eq!(vault.unlock("new").unwrap(), keys);
        }
    }

    #[test]
    fn new_codes_and_passwords_have_to_be_new() {
        let vault = vault();
        let before = fs::read(&vault.path).unwrap();
        for replace_root in [false, true] {
            // Also if it only looks different to a computer.
            for same in ["right", "\u{ff52}ight"] {
                let refused = vault.change_password("right", same, replace_root);
                assert!(matches!(refused, Err(Error::Refused(_))));
            }
        }
        let change = |old: &str, new: &str, code: u8| {
            let key = Key::fill(|own| own.fill(code));
            let (old, new) = (old.into(), new.into());
            change_password(
                &vault.path,
                &read(&vault.path).unwrap(),
                &old,
                &new,
                &vault.device,
                COST,
                Some(&key),
            )
        };
        assert!(matches!(change("right", "new", 7), Err(Error::Refused(_))));
        assert_eq!(fs::read(&vault.path).unwrap(), before);
        change("right", "new", 8).unwrap();
        for code in [7, 8] {
            let used = change("new", "newer", code);
            assert!(matches!(used, Err(Error::Refused(_))));
        }
        // An older file opens with the password from then, and not with the one from now.
        fs::write(&vault.path, before).unwrap();
        assert!(matches!(vault.unlock("new"), Err(Error::WrongKey)));
        assert!(vault.unlock("right").is_ok());
    }

    #[test]
    fn failed_writes_change_nothing() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let id = vault.store.put(None, &login("one", "a"), key).unwrap();
        let before = fs::read(&vault.path).unwrap();

        let full = files::full_disk();
        let store = &mut vault.store;
        assert!(store.put(Some(id), &login("two", "b"), key).is_err());
        assert!(store.put(None, &passkey(), key).is_err());
        assert!(store.remove(id, key).is_err());
        assert_eq!(store.list()[0].about, login("one", "").about());
        assert_eq!(store.get(id, key).unwrap(), login("one", "a"));
        assert!(vault.change_password("right", "new", true).is_err());
        assert_eq!(fs::read(&vault.path).unwrap(), before);

        drop(full);
        vault.store.put(None, &passkey(), key).unwrap();
        assert_eq!(vault.load().unwrap().list().len(), 2);
    }

    #[test]
    fn wrong_keys_and_large_items_are_not_saved() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let before = fs::read(&vault.path).unwrap();
        assert!(vault.store.put(None, &passkey(), &Key::random()).is_err());
        let large = login("large", &"x".repeat(MOST_IN_ITEM));
        assert!(matches!(
            vault.store.put(None, &large, key),
            Err(Error::Refused(_))
        ));
        // One bad item stops all.
        let items = [passkey(), large].map(Entry::new);
        assert!(vault.store.add_all(&items, key).is_err());
        assert!(vault.store.list().is_empty());
        assert_eq!(fs::read(&vault.path).unwrap(), before);
    }

    #[test]
    fn has_no_more_codes_than_a_backup_may_have() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let sealed = crypto::seal(key, BACKUP_KEY, Key::random().bytes());
        let mut with = |count| {
            vault.store.list.replaced_backup_keys = vec![sealed.clone(); count];
            vault.store.write(key, MOST_IN_FILE, |_| Ok(())).unwrap();
            let before = fs::read(&vault.path).unwrap();
            let (old, new, code) = ("right".into(), "new".into(), Key::random());
            let result = change_password(
                &vault.path,
                &before,
                &old,
                &new,
                &vault.device,
                COST,
                Some(&code),
            );
            (result.is_ok(), fs::read(&vault.path).unwrap() == before)
        };
        assert_eq!(with(MOST_CODES), (false, true));
        assert_eq!(with(MOST_CODES - 1), (true, false));

        let contents = Contents {
            replaced_backup_keys: vec![Key::random().bytes().into(); MOST_CODES + 1],
            ..Contents::default()
        };
        let path = vault.folder.path().join("other");
        let (device, code) = (&vault.device, Key::random());
        let result = create(&path, &"right".into(), device, COST, &code, &contents);
        assert!(matches!(result, Err(Error::Refused(_))) && !path.exists());
    }

    /// Compares two times, because nobody knows how fast the computer is.
    #[test]
    fn four_times_the_items_do_not_take_sixteen_times_as_long() {
        let many = |what: &str, count: usize| -> Vec<_> {
            (0..count)
                .map(|number| Entry::new(login(&format!("{what}{number}"), "")))
                .collect()
        };
        let time = |count: usize| {
            let mut vault = vault();
            let key = &vault.keys.items;
            let [first, again, others] = ["one", "one", "other"].map(|it| many(it, count));
            let start = Instant::now();
            vault.store.add_all(&first, key).unwrap();
            // With other ids, so that the contents have to be compared.
            vault.store.add_all(&again, key).unwrap();
            assert_eq!(vault.store.list().len(), count);
            vault.store.add_all(&others, key).unwrap();
            start.elapsed()
        };
        // Something else may slow down one of them, but not each time.
        assert!((0..3).any(|_| time(20_000) < 8 * time(5_000)));

        // None of these has to be encrypted first.
        let mut vault = vault();
        let too_many = many("one", MOST_ITEMS + 1);
        assert!((0..3).any(|_| {
            let start = Instant::now();
            let result = vault.store.add_all(&too_many, &vault.keys.items);
            assert!(matches!(result, Err(Error::Refused(_))));
            start.elapsed() < time(5_000)
        }));
    }

    /// The clock may have been wrong when the older one was made.
    #[test]
    fn a_new_passkey_is_the_newest_of_its_site() {
        let mut vault = vault();
        let key = &vault.keys.items;
        vault.store.put(None, &passkey(), key).unwrap();
        let later = now() + 1000;
        vault.store.list.summaries[0].changed = later;
        vault.store.put(None, &passkey(), key).unwrap();
        vault.store.put(None, &login("one", "a"), key).unwrap();
        let changed: Vec<_> = vault.store.list().iter().map(|it| it.changed).collect();
        assert!(changed[1] >= later && changed[2] < later);
    }

    #[test]
    fn more_than_a_file_may_have_is_not_saved() {
        let mut vault = vault();
        let before = fs::read(&vault.path).unwrap();
        vault.store.items.push(vec![0; MOST_IN_FILE]);
        let result = (vault.store).write(&vault.keys.items, MOST_IN_FILE, |_| Ok(()));
        assert!(matches!(result, Err(Error::Refused(_))));
        assert_eq!(fs::read(&vault.path).unwrap(), before);
    }

    #[test]
    fn ignores_what_a_crash_left_behind() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let left_over = vault.folder.path().join("vault.new");
        fs::write(&left_over, "half a fi").unwrap();
        assert!(vault.load().unwrap().list().is_empty());
        vault.store.put(None, &passkey(), key).unwrap();
        assert_eq!(vault.load().unwrap().list().len(), 1);
        assert!(!left_over.exists());
    }

    #[test]
    fn notices_mixed_up_items() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let first = vault.store.put(None, &login("one", "a"), key).unwrap();
        vault.store.put(None, &login("two", "b"), key).unwrap();
        let (_, old) = parts(&vault);
        vault
            .store
            .put(Some(first), &login("one", "c"), key)
            .unwrap();
        let (start, items) = parts(&vault);
        let [one, two] = [&items[0], &items[1]];
        assert_eq!(old[0].len(), one.len());

        let build = |items: &[&Vec<u8>]| {
            let items = items.iter().flat_map(|item| item.iter());
            start.iter().chain(items).copied().collect::<Vec<u8>>()
        };
        for (what, items) in [
            ("swapped", &[two, one][..]),
            ("removed", &[one]),
            ("removed", &[two]),
            ("all removed", &[]),
            ("repeated at the end", &[one, two, two]),
            ("repeated instead of another", &[one, one]),
            ("an older version", &[&old[0], two]),
            ("an older version added", &[one, two, &old[0]]),
        ] {
            assert!(is_damaged(vault.try_file(&build(items))), "{what}");
        }
        assert!(vault.try_file(&build(&[one, two])).is_ok());
    }

    /// Each file is kept after every kind of change, and then all their parts are put together.
    #[test]
    fn parts_of_different_files_never_fit() {
        let mut vault = vault();
        let passwords = ["right", "second", "third", "fourth"];
        let mut files = Vec::new();
        for (place, password) in passwords.iter().enumerate() {
            if place > 0 {
                let keys = vault
                    .change_password(passwords[place - 1], password, place == 2)
                    .unwrap();
                vault.store = Store::load(&vault.path, &keys.items).unwrap();
                vault.keys = keys;
            }
            files.push((place, fs::read(&vault.path).unwrap()));
            let item = login(password, "a");
            vault.store.put(None, &item, &vault.keys.items).unwrap();
            files.push((place, fs::read(&vault.path).unwrap()));
        }
        for (one, start) in &files {
            for (other, rest) in &files {
                let mixed = [&start[..HEADER], &rest[HEADER..]].concat();
                fs::write(&vault.path, mixed).unwrap();
                for (place, password) in passwords.iter().enumerate() {
                    // With the start and the rest from the same time, this is a complete file.
                    let is_right = one == other && place == *one;
                    let what = format!("{one}, {other}, {password}");
                    assert_eq!(vault.unlock(password).is_ok(), is_right, "{what}");
                }
            }
        }
    }

    /// Even a list with the right hashes can't pass off an item as another.
    #[test]
    fn items_are_tied_to_their_place() {
        let mut vault = vault();
        let key = &vault.keys.items;
        let first = vault.store.put(None, &login("one", "a"), key).unwrap();
        let second = vault.store.put(None, &login("two", "b"), key).unwrap();
        let store = &mut vault.store;
        store.items.swap(0, 1);
        assert!(store.get(first, key).is_err());
        store.items.swap(0, 1);
        store.list.seals[0].version += 1;
        assert!(store.get(first, key).is_err());
        store.list.summaries[1].about = passkey().about();
        assert!(store.get(second, key).is_err());
    }

    #[test]
    fn notices_every_changed_byte() {
        let mut vault = vault();
        let key = &vault.keys.items;
        vault.store.put(None, &login("one", "a"), key).unwrap();
        let file = fs::read(&vault.path).unwrap();
        for place in 0..file.len() {
            for change in [1, 0xff] {
                let mut changed = file.clone();
                changed[place] ^= change;
                let result = vault.try_file(&changed);
                if place == MAGIC.len() {
                    assert!(matches!(result, Err(Error::Unsupported(_))));
                } else {
                    assert!(is_damaged(result), "byte {place}");
                }
            }
        }
        assert!(vault.try_file(&file).is_ok());
    }

    #[test]
    fn notices_every_cut() {
        let mut vault = vault();
        let key = &vault.keys.items;
        vault.store.put(None, &login("one", "a"), key).unwrap();
        let file = fs::read(&vault.path).unwrap();
        for size in 0..file.len() {
            assert!(is_damaged(vault.try_file(&file[..size])), "{size} bytes");
        }
        assert!(is_damaged(vault.try_file(&[&file[..], &[0]].concat())));
    }

    /// An attacker can work out the checksum, but not make the header fit the root key.
    #[test]
    fn password_settings_are_tied_to_the_root_key() {
        let vault = vault();
        let file = fs::read(&vault.path).unwrap();
        let with_checksum = |place: usize, change: u8| {
            let mut file = file.clone();
            file[place] ^= change;
            let checksum = crypto::sha256(&file[..HEADER - 32]);
            file[HEADER - 32..HEADER].copy_from_slice(&checksum);
            file
        };
        // The salt, a little more memory, more passes, and the root key itself.
        for (place, change) in [(8, 1), (24, 1), (28, 2), (SETTINGS, 1)] {
            let result = vault.try_file(&with_checksum(place, change));
            assert!(matches!(result, Err(Error::WrongKey)), "byte {place}");
        }
        // Far too much memory and passes, and no lanes.
        for (place, change) in [(27, 0xff), (30, 1), (32, 1)] {
            assert!(is_damaged(vault.try_file(&with_checksum(place, change))));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]

        #[test]
        fn random_files_are_refused(
            data in prop::collection::vec(any::<u8>(), 0..600),
            start in 0..3,
        ) {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("vault");
            let key = Key::random();
            // From nothing, to everything that can be made without a key.
            let mut file = Vec::new();
            if start > 0 {
                file.extend_from_slice(b"RBVAULT\x01");
            }
            if start > 1 {
                file.extend_from_slice(&[0; HEADER - 8 - 32]);
                file[24..36].copy_from_slice(&[64, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]);
                file.extend_from_slice(&crypto::sha256(&file));
            }
            file.extend_from_slice(&data);
            fs::write(&path, file).unwrap();
            prop_assert!(unlock(&path, &"x".into(), &key).is_err());
            prop_assert!(Store::load(&path, &key).is_err());
        }

        /// The parser holds even if the encryption doesn't.
        #[test]
        fn random_contents_never_panic(data in prop::collection::vec(any::<u8>(), 0..600)) {
            let _ = decode::<Item>(&data);
            let _ = decode::<List>(&data);
        }
    }
}
