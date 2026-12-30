//! Encrypted backups in a folder on the same computer.
//!
//! A thief who copies a backup can try to break it for years, so it is encrypted with a key of 256
//! random bits, and never with anything that comes from the master password. Only the recovery
//! code opens it.
//!
//! A file has a mark with the version, a random salt, a key check, an encrypted stamp, the encrypted
//! contents, and a checksum of all that. The stamp has the number and the time of the backup, and the
//! line of the vault that made it: see [`History`]. The key check and the keys for the stamp and the
//! contents come from the backup key and the salt, and none says anything about another. The checksum
//! tells damage by accident from a wrong code; changes on purpose are caught by the encryption.
//!
//! Anyone who can write to the folder can give a file any name. So a name is only a hint for the
//! person, and everything here goes by the stamps that the backup key opens. They are at the start
//! of the files, so looking at all of them is quick.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::{self, FileType};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::crypto::OVERHEAD;
use crate::model::{Contents, Entry, History, Item, ItemId};
use crate::recovery::RecoveryCode;
use crate::secret::{self, KEY_SIZE, Key};
use crate::setup::lacks;
use crate::store::take_array;
use crate::{Error, Result, crypto, files};

/// How many backups are kept in any case, and for how many days the last one of the day.
const KEEP: usize = 5;
const KEEP_DAYS: usize = 7;
/// Nobody has made this many recovery codes. For each one, the vault looks at all backups.
pub const MOST_CODES: usize = 1000;
/// Numbers start at the time in seconds, so real ones stay far below this. The next backup always needs
/// a higher one, so no impossible one may count.
const MOST_NUMBER: u64 = u64::MAX / 2;
const MARK: &[u8; 8] = b"RBBACKUP";
const VERSION: u8 = 2;
const CONTEXT: &[u8] = b"backup 2: contents\0";
const STAMP: &[u8] = b"backup 2: number, time and line";
const SALT_SIZE: usize = 32;
const STAMP_SIZE: usize = 8 + 8 + 16 + OVERHEAD;
const HEADER_SIZE: usize = MARK.len() + 1 + SALT_SIZE + KEY_SIZE + STAMP_SIZE;
const CHECKSUM_SIZE: usize = 32;
const CUT_OFF: Error = Error::Damaged("the backup was cut off");
/// The size of a file only says how many of these it fills, which is one for nearly everyone. Tests make many
/// small backups, and wiping them is slow there.
const PADDING_STEP: usize = if cfg!(test) { 64 * 1024 } else { 1024 * 1024 };
const MOST_CONTENTS: usize = 64 * 1024 * 1024;
const LARGEST_FILE: u64 = (MOST_CONTENTS + 2 * PADDING_STEP) as u64;

const NAME_START: &str = "backup-";
const NAME_END: &str = ".rbvault";
/// At least this many digits for each of the two numbers in a name, so that names sort.
const DIGITS: usize = 12;
/// Hexadecimal digits of the salt after them, in case two folders with backups are put together.
const SALT_DIGITS: usize = 8;

/// A file with the name of a backup. Its name may be wrong, so this is only for the time before the
/// person has typed the recovery code: see [`look`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub path: PathBuf,
    /// Seconds since 1970, from the name.
    pub made: u64,
}

/// A backup as its encrypted stamp describes it. The contents may still turn out to be damaged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    /// Seconds since 1970. The clock may have been wrong.
    pub made: u64,
    /// Goes up with each backup, whatever the clock says.
    pub number: u64,
    /// The name isn't the one that this backup was given, so somebody copied or renamed it.
    pub is_renamed: bool,
    /// The same only in copies.
    pub salt: [u8; SALT_SIZE],
    /// See [`History::line`].
    pub line: [u8; 16],
}

impl Backup {
    pub fn is_copy_of(&self, other: &Self) -> bool {
        self.salt == other.salt
    }

    /// Refused if another one has its name by now, or the person would hear about one and get another.
    pub fn open(&self, backup_key: &Key) -> Result<Contents> {
        let (backup, contents) = read(&self.path, backup_key)?;
        if backup.is_copy_of(self) {
            Ok(contents)
        } else {
            Err(Error::Refused(
                "another program has just exchanged a backup, so try again",
            ))
        }
    }
}

impl History {
    /// Whether a backup is an older state of this vault. All others are foreign, and only the person
    /// decides about them.
    pub fn has(&self, backup: &Backup) -> bool {
        backup.line == self.line || self.before.contains(&backup.salt)
    }

    /// Whether a backup may be removed without asking.
    pub fn may_remove(&self, backup: &Backup) -> bool {
        backup.line == self.line || (!self.keeps_before && self.has(backup))
    }
}

/// What [`look`] found.
#[derive(Debug, Default)]
pub struct Found {
    /// Those that the backup key opens, the newest first. Copies come right after the backup that
    /// still has its name.
    pub own: Vec<Backup>,
    /// The backup key fits these, but their stamps are damaged. So nobody can tell whose they are.
    pub unclear: Vec<PathBuf>,
    /// Those of a code that this vault doesn't know. Nobody can tell without it what is in them.
    unknown: Vec<PathBuf>,
    /// These can't be read, at least for now, or have a damaged start. Links with the name of a backup
    /// are here too, as a backup may be elsewhere now. Nobody can tell what is in them.
    pub unreadable: Vec<PathBuf>,
}

impl Found {
    /// All that can't be read. Slower, because it reads the whole files that seem to need another code:
    /// damage in the salt or the key check looks the same.
    pub fn all_unreadable(&self) -> Vec<PathBuf> {
        let is_whole = |path: &Path| {
            files::read(path, LARGEST_FILE).is_ok_and(|data| without_checksum(&data).is_ok())
        };
        let damaged = self.unknown.iter().filter(|path| !is_whole(path));
        self.unreadable.iter().chain(damaged).cloned().collect()
    }

    /// Backups of codes that this vault doesn't know, unless their names say that they were made
    /// before `since`. Some may only be damaged. Finding that out would take as long as whoever put
    /// them there likes, and this is asked at each unlock.
    pub fn of_unknown_codes(&self, since: u64) -> Vec<PathBuf> {
        let is_later =
            |path: &&PathBuf| parse_name(&name_of(path)).is_none_or(|(_, made)| made >= since);
        self.unknown.iter().filter(is_later).cloned().collect()
    }
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Makes a backup, and removes old ones once it is sure that this one opens. The newest five stay,
/// and the last one of each of the last seven days that have any, so that a few bad changes in a
/// row can't push out everything from before.
///
/// Only older states of this vault that open are counted, or removed: see [`History`]. Others belong
/// to another vault or code, and may be all that is left of it. Damaged ones may still be of use to
/// somebody, and the vault didn't name those that were renamed.
pub fn write(folder: &Path, backup_key: &Key, contents: &Contents) -> Result<PathBuf> {
    let path = add(folder, backup_key, contents)?;
    // The new backup is fine even if an old one can't be removed now. The next one tries again.
    let _ = remove_old(folder, backup_key, &contents.history);
    Ok(path)
}

fn remove_old(folder: &Path, backup_key: &Key, history: &History) -> Result<()> {
    let mut days = Vec::new();
    let mut count = 0;
    for backup in look(folder, backup_key, &[])?.own {
        let counts = history.may_remove(&backup) && !backup.is_renamed;
        if !counts || backup.open(backup_key).is_err() {
            continue;
        }
        let day = backup.made / (24 * 60 * 60);
        let is_last_of_day = !days.contains(&day);
        if is_last_of_day {
            days.push(day);
        }
        count += 1;
        if count > KEEP && !(is_last_of_day && days.len() <= KEEP_DAYS) {
            fs::remove_file(&backup.path)?;
        }
    }
    // Only what a crash left behind.
    remove_if(folder, |_, _| Ok(false))
}

/// All files with the name of a backup, the newest first if the names are right.
pub fn list(folder: &Path) -> Result<Vec<Named>> {
    let mut found: Vec<_> = (files_in(folder)?.into_iter())
        .filter_map(|path| Some((parse_name(&name_of(&path))?, path)))
        .collect();
    found.sort_by(|one, other| other.cmp(one));
    let named = found.into_iter();
    Ok(named
        .map(|((_, made), path)| Named { path, made })
        .collect())
}

/// Finds all backups in a folder, whatever their names are. `replaced` are the keys that this vault
/// used before.
pub fn look(folder: &Path, backup_key: &Key, replaced: &[Key]) -> Result<Found> {
    let mut found = Found {
        unreadable: entries_in(folder, FileType::is_symlink)?,
        ..Found::default()
    };
    (found.unreadable).retain(|link| parse_name(&name_of(link)).is_some());
    for path in files_in(folder)? {
        if is_left_over(&name_of(&path)) {
            continue;
        }
        let Ok(start) = read_start(&path) else {
            found.unreadable.push(path);
            continue;
        };
        let Ok(header) = split_header(&start) else {
            if start.starts_with(MARK) || parse_name(&name_of(&path)).is_some() {
                found.unreadable.push(path);
            }
            continue;
        };
        if header.fits(backup_key) {
            match header.describe(path.clone(), backup_key) {
                Ok(backup) => found.own.push(backup),
                Err(_) => found.unclear.push(path),
            }
        } else if !replaced.iter().any(|key| header.fits(key)) {
            found.unknown.push(path);
        }
    }
    (found.own).sort_by_cached_key(|it| {
        let path = it.path.clone();
        (Reverse(it.number), it.salt, it.is_renamed, path)
    });
    Ok(found)
}

/// Backups that this key opens, but that aren't older states of this vault. They may be of another
/// computer whose vault has the same recovery code.
pub fn foreign(folder: &Path, backup_key: &Key, history: &History) -> Result<Vec<PathBuf>> {
    let found = look(folder, backup_key, &[])?;
    let others = found.own.into_iter().filter(|it| !history.has(it));
    Ok(others.map(|it| it.path).chain(found.unclear).collect())
}

/// Opens a backup. [`Error::WrongKey`] means that it is for another code.
pub fn open(path: &Path, code: &RecoveryCode) -> Result<Contents> {
    open_with_key(path, &code.backup_key())
}

/// Gives items from a file other ids if they lack something that a backup has under the same one.
/// Otherwise they would count as newer versions of that, whoever wrote the file.
pub fn renew_ids(folder: &Path, backup_key: &Key, entries: &mut [Entry]) {
    let Ok(found) = look(folder, backup_key, &[]) else {
        // Nobody can tell which ones the backups have.
        entries.iter_mut().for_each(|it| it.id = it.id.renewed());
        return;
    };
    let mut newest: HashMap<ItemId, Item> = HashMap::new();
    for backup in found.own {
        let contents = backup.open(backup_key);
        for entry in contents.into_iter().flat_map(|it| it.items) {
            newest.entry(entry.id).or_insert(entry.item);
        }
    }
    for entry in entries {
        if (newest.get(&entry.id)).is_some_and(|it| lacks(&entry.item, it)) {
            entry.id = entry.id.renewed();
        }
    }
}

/// Whether this backup, the newest one, has exactly these items, and knows what the person has
/// confirmed.
pub fn is_current(newest: Option<&Backup>, backup_key: &Key, contents: &Contents) -> bool {
    newest.is_some_and(|newest| {
        !newest.is_renamed
            && newest
                .open(backup_key)
                .is_ok_and(|it| it.items == contents.items && it.history == contents.history)
    })
}

/// The folder for backups. It stays on this computer: other people's servers don't need a copy.
pub fn default_folder() -> Result<PathBuf> {
    let base = local_data_folder().ok_or(Error::Unsupported("a folder for the person's data"))?;
    folder_in(&base)
}

fn folder_in(base: &Path) -> Result<PathBuf> {
    let browser = base.join("RustyBrowser");
    let folder = browser.join("Vault Backups");
    for path in [&browser, &folder] {
        match check_folder(path) {
            Err(Error::NotFound) => {}
            result => result?,
        }
    }
    let synced = Error::Refused("the folder for backups is copied to a cloud service");
    if is_synced(&folder) {
        return Err(synced);
    }
    files::make_private_folder(&folder)?;
    // A folder further up can be a link into a synced one.
    if is_synced(&folder.canonicalize()?) {
        return Err(synced);
    }
    Ok(folder)
}

/// The local folder, and not the roaming one, which Windows copies to other computers at work.
#[cfg(windows)]
fn local_data_folder() -> Option<PathBuf> {
    folder_from_environment("LOCALAPPDATA")
}

#[cfg(target_os = "macos")]
fn local_data_folder() -> Option<PathBuf> {
    folder_from_environment("HOME").map(|home| home.join("Library/Application Support"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn local_data_folder() -> Option<PathBuf> {
    folder_from_environment("XDG_DATA_HOME")
        .or_else(|| folder_from_environment("HOME").map(|home| home.join(".local/share")))
}

fn folder_from_environment(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Whether a folder has the name that a cloud service gives to its own.
fn is_synced(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy().to_lowercase();
        // With a company or account after it, such as "OneDrive - Example".
        ["onedrive", "dropbox", "google drive"]
            .iter()
            .any(|service| name.starts_with(service))
            // iCloud Drive on macOS, other services on macOS, and iCloud Drive on Windows.
            || ["mobile documents", "cloudstorage", "iclouddrive"].contains(&name.as_str())
    })
}

/// Fails unless this is a real folder. A link in its place could lead anywhere.
fn check_folder(folder: &Path) -> Result<()> {
    // Without a slash at the end, which would follow the link.
    let folder: PathBuf = folder.components().collect();
    if fs::symlink_metadata(folder)?.is_dir() {
        Ok(())
    } else {
        Err(Error::Refused("the folder for backups isn't a real folder"))
    }
}

/// Writes a new backup and opens it again. Nothing old is touched.
pub fn add(folder: &Path, backup_key: &Key, contents: &Contents) -> Result<PathBuf> {
    match check_folder(folder) {
        Err(Error::NotFound) => {}
        result => result?,
    }
    files::make_private_folder(folder)?;
    let own = look(folder, backup_key, &[])?.own;
    // Goes up even if the clock goes back, or was wrong on another computer.
    let next = own.first().map_or(0, |it| it.number + 1);
    let number = next.max(contents.made);
    if number > MOST_NUMBER {
        return Err(Error::Refused(
            "no backup can have a higher number than the newest one, so move that one away",
        ));
    }
    let salt = crypto::random_array();
    let data = encode(backup_key, contents, number, &salt)?;
    let path = folder.join(new_name(number, contents.made, &salt));
    files::replace(&path, &data)?;
    let result = open_with_key(&path, backup_key).and_then(|written| {
        if written == *contents {
            Ok(path.clone())
        } else {
            Err(Error::Damaged("the new backup has other contents"))
        }
    });
    if result.is_err() {
        // It must not count as one of the newest five.
        let _ = fs::remove_file(&path);
    }
    result
}

fn new_name(number: u64, made: u64, salt: &[u8; SALT_SIZE]) -> String {
    let [a, b, c, d, ..] = *salt;
    let salt = u32::from_be_bytes([a, b, c, d]);
    format!("{NAME_START}{number:0DIGITS$}-{made:0DIGITS$}-{salt:0SALT_DIGITS$x}{NAME_END}")
}

/// The number and the time in the name of a backup, or nothing if it's another file.
fn parse_name(name: &str) -> Option<(u64, u64)> {
    let rest = name.strip_prefix(NAME_START)?.strip_suffix(NAME_END)?;
    let (order, rest) = rest.split_once('-')?;
    let (time, salt) = rest.split_once('-')?;
    let number = |text: &str| {
        let is_right = text.len() >= DIGITS && text.bytes().all(|byte| byte.is_ascii_digit());
        if is_right { text.parse().ok() } else { None }
    };
    let is_right = salt.len() == SALT_DIGITS
        && salt
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if is_right {
        Some((number(order)?, number(time)?))
    } else {
        None
    }
}

/// Only backups that were never finished have such a name.
fn is_left_over(name: &str) -> bool {
    (name.strip_suffix(".new")).is_some_and(|name| parse_name(name).is_some())
}

/// All real files in the folder. None if it's missing.
fn files_in(folder: &Path) -> Result<Vec<PathBuf>> {
    entries_in(folder, FileType::is_file)
}

fn entries_in(folder: &Path, is_wanted: impl Fn(&FileType) -> bool) -> Result<Vec<PathBuf>> {
    match check_folder(folder) {
        Err(Error::NotFound) => return Ok(Vec::new()),
        result => result?,
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type().is_ok_and(|kind| is_wanted(&kind)) {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

/// Removes all older states of this vault that were made with one of these keys, whatever their names
/// are, and what a crash left behind. Tries all before it fails.
pub fn remove_made_with(folder: &Path, keys: &[Key], history: &History) -> Result<()> {
    // The rest of it may be damaged, but these keys still open what is left.
    remove_if(folder, |path, header| {
        Ok(keys.iter().any(|key| header.may_remove(path, key, history)))
    })
}

/// Removes all older states of this vault with this key that [may have](may_have) something. Tries
/// all before it fails.
pub fn remove_with(
    folder: &Path,
    backup_key: &Key,
    history: &History,
    has_it: impl Fn(&Contents) -> bool,
) -> Result<()> {
    remove_if(folder, |path, header| {
        Ok(header.may_remove(path, backup_key, history) && may_have(path, backup_key, &has_it)?)
    })
}

/// Whether a backup with this key has something, or could have it because it's damaged.
pub fn may_have(path: &Path, backup_key: &Key, has_it: impl Fn(&Contents) -> bool) -> Result<bool> {
    match open_with_key(path, backup_key) {
        Ok(contents) => Ok(has_it(&contents)),
        Err(Error::Damaged(_)) => Ok(true),
        Err(error) => Err(error),
    }
}

fn remove_if(
    folder: &Path,
    is_unwanted: impl Fn(&Path, &Header<'_>) -> Result<bool>,
) -> Result<()> {
    let mut result = Ok(());
    for path in files_in(folder)? {
        let decision = if is_left_over(&name_of(&path)) {
            Ok(true)
        } else {
            // One that can't be read is an error under any name, as it could be a backup.
            read_start(&path).and_then(|start| {
                split_header(&start).map_or(Ok(false), |it| is_unwanted(&path, &it))
            })
        };
        let removed = decision.and_then(|is_unwanted| {
            if is_unwanted {
                fs::remove_file(&path)?;
            }
            Ok(())
        });
        if let Err(error) = removed {
            result = Err(error);
        }
    }
    // So that they don't come back after a power cut.
    files::sync_folder_of(&folder.join("any"))?;
    result
}

/// As much of a file as [`split_header`] needs.
fn read_start(path: &Path) -> Result<Vec<u8>> {
    let mut start = Vec::with_capacity(HEADER_SIZE);
    files::open(path)?
        .take(HEADER_SIZE as u64)
        .read_to_end(&mut start)?;
    Ok(start)
}

/// The part before the encrypted contents.
struct Header<'a> {
    salt: &'a [u8; SALT_SIZE],
    key_check: &'a [u8; KEY_SIZE],
    stamp: &'a [u8; STAMP_SIZE],
}

impl Header<'_> {
    fn fits(&self, backup_key: &Key) -> bool {
        key_check(backup_key, self.salt) == Key::take(&mut self.key_check.clone())
    }

    fn may_remove(&self, path: &Path, backup_key: &Key, history: &History) -> bool {
        self.fits(backup_key)
            && (self.describe(path.to_owned(), backup_key)).is_ok_and(|it| history.may_remove(&it))
    }

    fn describe(&self, path: PathBuf, backup_key: &Key) -> Result<Backup> {
        let stamp = crypto::open(&stamp_key(backup_key, self.salt), STAMP, self.stamp)
            .map_err(|_| Error::Damaged("the start of the backup"))?;
        let mut rest = stamp.reveal();
        let number = u64::from_le_bytes(take_array(&mut rest)?);
        let made = u64::from_le_bytes(take_array(&mut rest)?);
        if number > MOST_NUMBER {
            return Err(Error::Damaged("the number of the backup"));
        }
        Ok(Backup {
            is_renamed: name_of(&path) != new_name(number, made, self.salt),
            path,
            made,
            number,
            salt: *self.salt,
            line: take_array(&mut rest)?,
        })
    }
}

/// Makes sure that nothing in a backup is damaged.
fn without_checksum(data: &[u8]) -> Result<&[u8]> {
    let (body, checksum) = data.split_last_chunk::<CHECKSUM_SIZE>().ok_or(CUT_OFF)?;
    if crypto::sha256(body) == *checksum {
        Ok(body)
    } else {
        Err(Error::Damaged("the backup was changed or cut off"))
    }
}

fn key_check(backup_key: &Key, salt: &[u8]) -> Key {
    backup_key.combine(salt, "backup: key check")
}

fn stamp_key(backup_key: &Key, salt: &[u8]) -> Key {
    backup_key.combine(salt, "backup: number and time")
}

fn contents_key(backup_key: &Key, salt: &[u8]) -> Key {
    backup_key.combine(salt, "backup: contents")
}

/// Each backup needs a new random `salt`.
pub(crate) fn encode(
    backup_key: &Key,
    contents: &Contents,
    number: u64,
    salt: &[u8; SALT_SIZE],
) -> Result<Vec<u8>> {
    let plain = secret::encode(contents, files::limit(MOST_CONTENTS))
        .ok_or(Error::Refused("too much for a backup"))?;

    let numbers = [number.to_le_bytes(), contents.made.to_le_bytes()].concat();
    let stamp = [&numbers[..], &contents.history.line].concat();
    let stamp = crypto::seal(&stamp_key(backup_key, salt), STAMP, &stamp);
    let sealed = crypto::seal_padded(
        &contents_key(backup_key, salt),
        &[CONTEXT, &stamp].concat(),
        &plain,
        PADDING_STEP,
    );
    let mut data = [
        MARK,
        &[VERSION][..],
        salt,
        key_check(backup_key, salt).bytes(),
        &stamp,
        &sealed,
    ]
    .concat();
    let checksum = crypto::sha256(&data);
    data.extend_from_slice(&checksum);
    Ok(data)
}

/// What a backup is and what is in it, from the same read. [`Error::WrongKey`] means that it is for another
/// code.
pub fn read(path: &Path, backup_key: &Key) -> Result<(Backup, Contents)> {
    let data = files::read(path, LARGEST_FILE)?;
    let contents = decode(backup_key, &data)?;
    let backup = split_header(&data)?.describe(path.to_owned(), backup_key)?;
    Ok((backup, contents))
}

pub fn open_with_key(path: &Path, backup_key: &Key) -> Result<Contents> {
    Ok(read(path, backup_key)?.1)
}

fn decode(backup_key: &Key, data: &[u8]) -> Result<Contents> {
    let (header, sealed) = check(backup_key, data)?;
    let key = contents_key(backup_key, header.salt);
    let plain = crypto::open_padded(&key, &[CONTEXT, header.stamp].concat(), sealed)
        .map_err(|_| Error::Damaged("the contents of the backup"))?;
    let contents: Contents =
        secret::decode(plain.reveal()).ok_or(Error::Damaged("the contents of the backup"))?;
    if contents.replaced_backup_keys.len() > MOST_CODES {
        return Err(Error::Damaged("the earlier recovery codes in the backup"));
    }
    Ok(contents)
}

/// Makes sure that a backup is whole and fits the key. Returns the encrypted contents too.
fn check<'a>(backup_key: &Key, data: &'a [u8]) -> Result<(Header<'a>, &'a [u8])> {
    let header = split_header(data)?;
    let body = without_checksum(data)?;
    let sealed = body.get(HEADER_SIZE..).ok_or(CUT_OFF)?;
    if !header.fits(backup_key) {
        return Err(Error::WrongKey);
    }
    Ok((header, sealed))
}

fn split_header(data: &[u8]) -> Result<Header<'_>> {
    let rest = data
        .strip_prefix(MARK)
        .ok_or(Error::Damaged("this isn't a backup"))?;
    let (version, rest) = rest.split_first().ok_or(CUT_OFF)?;
    if *version != VERSION {
        return Err(Error::Unsupported("a backup from another version"));
    }
    let (salt, rest) = rest.split_first_chunk().ok_or(CUT_OFF)?;
    let (key_check, rest) = rest.split_first_chunk().ok_or(CUT_OFF)?;
    let stamp = rest.first_chunk().ok_or(CUT_OFF)?;
    Ok(Header {
        salt,
        key_check,
        stamp,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::*;
    use crate::crypto::{PasswordCost, password_key};
    use crate::model::Login;

    fn contents(items: usize) -> Contents {
        let item = |number| {
            Item::Login(Login {
                name: format!("Example {number}"),
                username: "person".into(),
                password: "hunter2".into(),
                ..Login::default()
            })
        };
        Contents {
            made: 1,
            items: (0..items).map(|number| Entry::new(item(number))).collect(),
            ..Contents::default()
        }
    }

    #[test]
    fn every_backup_that_is_made_can_be_restored() {
        let key = Key::random();
        for number in [MOST_NUMBER - 1, MOST_NUMBER, MOST_NUMBER + 1, u64::MAX] {
            let folder = tempfile::tempdir().unwrap();
            let data = super::encode(&key, &made_at(1), number, &[1; SALT_SIZE]).unwrap();
            let there = folder.path().join("there");
            fs::write(&there, data).unwrap();
            assert_eq!(describe(&there, &key).is_ok(), number <= MOST_NUMBER);
            let new = write(folder.path(), &key, &made_at(2));
            // Only the last possible number leaves none for others. Impossible ones don't count.
            assert_eq!(new.is_err(), number == MOST_NUMBER);
            if let Ok(new) = new {
                assert!(describe(&new, &key).is_ok());
            }
            assert!(there.exists());
        }
    }

    #[test]
    fn a_list_of_countless_codes_is_not_read() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let with = |count| Contents {
            replaced_backup_keys: vec![[1; 32][..].into(); count],
            ..made_at(1)
        };
        write(folder.path(), &key, &with(MOST_CODES)).unwrap();
        let result = write(folder.path(), &key, &with(MOST_CODES + 1));
        assert!(matches!(result, Err(Error::Damaged(_))));
    }

    fn made_at(made: u64) -> Contents {
        Contents {
            made,
            ..contents(1)
        }
    }

    fn encode(key: &Key, contents: &Contents) -> Result<Vec<u8>> {
        super::encode(key, contents, 1, &crypto::random_array())
    }

    fn describe(path: &Path, key: &Key) -> Result<Backup> {
        Ok(read(path, key)?.0)
    }

    fn some_name() -> String {
        new_name(1, 1, &crypto::random_array())
    }

    fn names(folder: &Path) -> BTreeSet<String> {
        fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn with_new_checksum(mut data: Vec<u8>) -> Vec<u8> {
        data.truncate(data.len().saturating_sub(CHECKSUM_SIZE));
        let checksum = crypto::sha256(&data);
        data.extend_from_slice(&checksum);
        data
    }

    #[test]
    fn only_the_recovery_code_opens_a_backup() {
        let temporary = tempfile::tempdir().unwrap();
        let folder = temporary.path().join("backups");
        let code = RecoveryCode::generate();
        let contents = contents(3);
        let path = write(&folder, &code.backup_key(), &contents).unwrap();
        assert_eq!(open(&path, &code).unwrap(), contents);

        let other_code = RecoveryCode::generate();
        assert!(matches!(open(&path, &other_code), Err(Error::WrongKey)));
        let password = password_key(&"hunter2".into(), &[1; 16], PasswordCost::FOR_TESTS).unwrap();
        for key in [password, Key::random(), code.backup_key().derive("items")] {
            assert!(matches!(open_with_key(&path, &key), Err(Error::WrongKey)));
        }
    }

    #[test]
    fn another_backup_with_the_same_name_is_not_opened() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let [one, other] =
            [1, 2].map(|items| write(folder.path(), &key, &contents(items)).unwrap());
        let found = describe(&one, &key).unwrap();
        assert_eq!(found.open(&key).unwrap().items.len(), 1);
        fs::copy(other, one).unwrap();
        assert!(matches!(found.open(&key), Err(Error::Refused(_))));
    }

    #[test]
    fn files_say_nothing_about_the_contents() {
        let key = Key::random();
        let empty = encode(&key, &contents(0)).unwrap();
        let full = encode(&key, &contents(500)).unwrap();
        assert_eq!(empty.len(), full.len());
        let start = MARK.len() + 1;
        assert_eq!(empty[..start], full[..start]);
        // The same contents look different every time.
        let again = encode(&key, &contents(0)).unwrap();
        assert_ne!(empty[start..start + 64], again[start..start + 64]);
        assert!(!full.windows(7).any(|part| part == b"hunter2"));
    }

    #[test]
    fn keeps_the_newest_five() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        fs::write(folder.path().join("other.txt"), "stays").unwrap();
        let left_over = format!("{}.new", some_name());
        fs::write(folder.path().join(left_over), "from a crash").unwrap();

        let mut paths: Vec<_> = (0..7)
            .map(|items| write(folder.path(), &key, &contents(items)).unwrap())
            .collect();
        assert!(paths.is_sorted());
        paths.reverse();
        let backups = list(folder.path()).unwrap();
        assert!(backups.iter().map(|it| &it.path).eq(&paths[..KEEP]));
        let own = look(folder.path(), &key, &[]).unwrap().own;
        assert!(own.iter().map(|it| &it.path).eq(&paths[..KEEP]));
        assert!(own.iter().map(|it| it.number).eq([7, 6, 5, 4, 3]));
        assert!(own.iter().all(|it| it.made == 1 && !it.is_renamed));
        for (backup, items) in backups.iter().zip([6, 5, 4, 3, 2]) {
            let opened = open_with_key(&backup.path, &key).unwrap();
            assert_eq!(opened.items.len(), items);
        }
        assert_eq!(names(folder.path()).len(), KEEP + 1);
    }

    #[test]
    fn numbers_go_up_even_if_the_clock_goes_back() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        for (made, number) in [(100, 100), (100, 101), (5000, 5000), (100, 5001), (0, 5002)] {
            let path = write(folder.path(), &key, &made_at(made)).unwrap();
            let backup = describe(&path, &key).unwrap();
            assert_eq!((backup.made, backup.number), (made, number));
            assert_eq!(parse_name(&name_of(&path)), Some((number, made)));
            assert_eq!(list(folder.path()).unwrap()[0].path, path);
        }
        let other = Key::random();
        assert!(matches!(
            describe(&write(folder.path(), &key, &made_at(1)).unwrap(), &other),
            Err(Error::WrongKey)
        ));
        // Not even a clock that is wrong by thousands of years stops anything.
        for _ in 0..3 {
            let path = write(folder.path(), &key, &made_at(5_000_000_000_000)).unwrap();
            assert_eq!(list(folder.path()).unwrap()[0].path, path);
        }
    }

    #[test]
    fn copies_and_renamed_ones_are_not_counted() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let paths: Vec<_> = (0..KEEP)
            .map(|_| write(folder.path(), &key, &made_at(1)).unwrap())
            .collect();
        for number in 0..KEEP {
            fs::copy(&paths[0], folder.path().join(some_name())).unwrap();
            // Damaged ones have a stamp that opens, and the name that belongs to it.
            let salt = crypto::random_array();
            let mut data = super::encode(&key, &made_at(1), 90 + number as u64, &salt).unwrap();
            data.truncate(HEADER_SIZE + 100);
            fs::write(
                folder.path().join(new_name(90 + number as u64, 1, &salt)),
                data,
            )
            .unwrap();
        }
        let own = look(folder.path(), &key, &[]).unwrap().own;
        assert_eq!(own.iter().filter(|it| it.is_renamed).count(), KEEP);
        assert!(
            own[own.len() - KEEP..]
                .iter()
                .all(|it| it.is_copy_of(&own[own.len() - 1]))
        );
        assert!(!is_current(own.first(), &key, &contents(1)));

        let new = write(folder.path(), &key, &made_at(1)).unwrap();
        assert!(paths[1..].iter().all(|path| path.exists()) && !paths[0].exists());
        assert_eq!(names(folder.path()).len(), 3 * KEEP);
        let own = look(folder.path(), &key, &[]).unwrap().own;
        assert_eq!(own[0].path, new);
        let contents = open_with_key(&new, &key).unwrap();
        assert!(is_current(own.first(), &key, &contents));
        // The newest one under another name isn't good enough.
        fs::rename(&new, folder.path().join(some_name())).unwrap();
        let own = look(folder.path(), &key, &[]).unwrap().own;
        assert!(!is_current(own.first(), &key, &contents));
    }

    #[test]
    fn foreign_ones_are_not_counted() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let day = |day: u64| day * 24 * 60 * 60;
        let mut foreign: Vec<_> = (0..KEEP as u64 + KEEP_DAYS as u64 + 1)
            .map(|number| {
                // Each from a computer of its own, partly from the future.
                let contents = Contents {
                    history: History::begin(),
                    ..made_at(day(number * 5))
                };
                write(folder.path(), &key, &contents).unwrap()
            })
            .collect();
        let history = History::begin();
        let own = |made| Contents {
            history: history.clone(),
            ..made_at(made)
        };
        for number in 0..20 {
            write(folder.path(), &key, &own(day(number))).unwrap();
        }
        let mut found = super::foreign(folder.path(), &key, &history).unwrap();
        found.sort();
        foreign.sort();
        assert_eq!(found, foreign);
        assert_eq!(names(folder.path()).len(), foreign.len() + KEEP_DAYS);
        remove_made_with(folder.path(), &[key], &history).unwrap();
        assert!(foreign.iter().all(|path| path.exists()));
        assert_eq!(names(folder.path()).len(), foreign.len());
    }

    #[test]
    fn unrelated_files_are_ignored() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(list(&folder.path().join("missing")).unwrap(), []);
        for name in [
            "backup-1-000000000001-00000000.rbvault",
            "backup-000000000001-1-00000000.rbvault",
            "backup-+00000000001-000000000001-00000000.rbvault",
            "backup-000000000001-000000000001-0000000G.rbvault",
            "backup-000000000001-000000000001-0000000A.rbvault",
            "backup-000000000001-000000000001.rbvault",
            "backup-000000000001-00000000.rbvault",
            "backup-000000000001-000000000001-00000000.rbvault.new",
            "backup-é00000000001-000000000001-00000000.rbvault",
            "backup-.rbvault",
        ] {
            fs::write(folder.path().join(name), "").unwrap();
        }
        let name = "backup-000000000001-000000000001-00000000.rbvault";
        fs::create_dir(folder.path().join(name)).unwrap();
        assert_eq!(list(folder.path()).unwrap(), []);
    }

    #[test]
    fn backups_of_other_vaults_stay() {
        let folder = tempfile::tempdir().unwrap();
        let [other, own] = [(); 2].map(|()| RecoveryCode::generate());
        let old = write(folder.path(), &other.backup_key(), &contents(2)).unwrap();
        // Nobody can tell whose this is, or what a newer version does.
        let mut data = fs::read(&old).unwrap();
        data[MARK.len()] += 1;
        let newer = folder.path().join(some_name());
        fs::write(&newer, data).unwrap();
        for _ in 0..KEEP + 2 {
            write(folder.path(), &own.backup_key(), &contents(1)).unwrap();
        }
        assert_eq!(names(folder.path()).len(), KEEP + 2);
        let history = History::default();
        remove_made_with(folder.path(), &[own.backup_key()], &history).unwrap();
        assert_eq!(names(folder.path()).len(), 2);
        assert_eq!(open(&old, &other).unwrap().items.len(), 2);

        remove_made_with(
            folder.path(),
            &[Key::random(), other.backup_key()],
            &history,
        )
        .unwrap();
        assert!(!old.exists() && newer.exists());
    }

    #[test]
    fn damaged_ones_are_removed_too() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let old = write(folder.path(), &key, &contents(1)).unwrap();
        let mut data = fs::read(&old).unwrap();
        data.truncate(HEADER_SIZE + 100);
        fs::write(&old, data).unwrap();
        assert!(open_with_key(&old, &key).is_err());
        remove_made_with(folder.path(), &[key], &History::default()).unwrap();
        assert!(!old.exists());
    }

    #[test]
    fn backups_from_before_a_restore_stay() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let old = write(folder.path(), &key, &contents(3)).unwrap();
        let mut restored = contents(1);
        restored.history = History {
            before: vec![describe(&old, &key).unwrap().salt],
            keeps_before: true,
            ..History::begin()
        };
        for _ in 0..KEEP + 2 {
            write(folder.path(), &key, &restored).unwrap();
        }
        assert!(old.exists());
        assert_eq!(names(folder.path()).len(), KEEP + 1);
        restored.history.keeps_before = false;
        write(folder.path(), &key, &restored).unwrap();
        assert!(!old.exists());
    }

    /// An administrator can read everything, so this only tests something for others.
    #[cfg(unix)]
    #[test]
    fn unreadable_backups_stay() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let old = write(folder.path(), &key, &contents(1)).unwrap();
        fs::set_permissions(&old, PermissionsExt::from_mode(0o000)).unwrap();
        if fs::File::open(&old).is_ok() {
            return;
        }
        for _ in 0..KEEP + 2 {
            write(folder.path(), &key, &contents(1)).unwrap();
        }
        assert!(old.exists());
        assert_eq!(names(folder.path()).len(), KEEP + 1);
        // Nobody may be told that it's gone, whatever its name is now.
        let gone = || {
            remove_made_with(
                folder.path(),
                std::slice::from_ref(&key),
                &History::default(),
            )
        };
        assert!(gone().is_err());
        let renamed = folder.path().join("mine");
        fs::rename(old, &renamed).unwrap();
        assert!(gone().is_err());
        let found = look(folder.path(), &key, &[]).unwrap();
        assert_eq!(found.unreadable, [renamed]);
    }

    /// The days that are left, the newest backup first.
    fn days_left(folder: &Path, key: &Key) -> Vec<u64> {
        let own = look(folder, key, &[]).unwrap().own;
        own.iter().map(|it| it.made / (24 * 60 * 60)).collect()
    }

    #[test]
    fn a_wrong_clock_does_not_end_the_daily_backups() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        // The clock is wrong for the first one, and once more in the other direction.
        let days = [90_000, 1, 20_000, 20_001, 20_002, 20_003, 20_004, 20_005];
        for number in days {
            for time in [1, 2] {
                let made = number * 24 * 60 * 60 + time;
                let new = write(folder.path(), &key, &made_at(made)).unwrap();
                // The new one is always first, so it always stays.
                assert_eq!(look(folder.path(), &key, &[]).unwrap().own[0].path, new);
            }
        }
        let left = days_left(folder.path(), &key);
        assert!((20_000..=20_005).all(|day| left.contains(&day)));
    }

    #[test]
    fn quick_changes_leave_older_days() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        // Two on each of nine days, and then many on one, after a gap.
        for number in (0..9).flat_map(|day| [day, day]).chain([20; 8]) {
            let made = (20_000 + number) * 24 * 60 * 60;
            write(folder.path(), &key, &made_at(made)).unwrap();
        }
        let left: Vec<_> = (days_left(folder.path(), &key).into_iter())
            .map(|day| day - 20_000)
            .collect();
        assert_eq!(left, [20, 20, 20, 20, 20, 8, 7, 6, 5, 4, 3]);
    }

    #[test]
    fn a_failed_backup_leaves_the_old_ones() {
        let temporary = tempfile::tempdir().unwrap();
        let folder = temporary.path().join("backups");
        let key = Key::random();
        for _ in 0..KEEP {
            write(&folder, &key, &contents(1)).unwrap();
        }
        let before = names(&folder);

        let mut too_much = contents(1);
        too_much.items.push(Entry::new(Item::Login(Login {
            name: "x".repeat(MOST_CONTENTS),
            ..Login::default()
        })));
        assert!(write(&folder, &key, &too_much).is_err());
        assert_eq!(names(&folder), before);

        // A file in place of the folder.
        let file = temporary.path().join("file");
        fs::write(&file, "stays").unwrap();
        assert!(write(&file, &key, &contents(1)).is_err());
        assert!(list(&file).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"stays");
    }

    /// Its owner can always make it writable again, so that is what happens.
    #[cfg(unix)]
    #[test]
    fn a_read_only_folder_loses_nothing() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        write(folder.path(), &key, &contents(1)).unwrap();
        fs::set_permissions(folder.path(), PermissionsExt::from_mode(0o500)).unwrap();
        write(folder.path(), &key, &contents(2)).unwrap();
        let sizes = list(folder.path()).unwrap().into_iter().map(|backup| {
            let opened = open_with_key(&backup.path, &key).unwrap();
            opened.items.len()
        });
        assert!(sizes.eq([2, 1]));
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().unwrap();
        let elsewhere = temporary.path().join("elsewhere");
        let link = temporary.path().join("link");
        let key = Key::random();
        let old = write(&elsewhere, &key, &contents(1)).unwrap();
        symlink(&elsewhere, &link).unwrap();
        for folder in [link.clone(), link.join("")] {
            assert!(write(&folder, &key, &contents(1)).is_err());
            assert!(list(&folder).is_err());
        }
        assert_eq!(names(&elsewhere).len(), 1);

        // A link that looks like a backup isn't one.
        let inside = elsewhere.join(some_name());
        symlink(temporary.path().join("missing"), inside).unwrap();
        assert_eq!(list(&elsewhere).unwrap().len(), 1);
        assert_eq!(list(&elsewhere).unwrap()[0].path, old);

        // Neither in place of the browser's own folders.
        let base = temporary.path().join("base");
        fs::create_dir(&base).unwrap();
        symlink(&elsewhere, base.join("RustyBrowser")).unwrap();
        assert!(folder_in(&base).is_err());
        // A pipe would block, and a folder isn't a file.
        assert!(open_with_key(Path::new("/dev/zero"), &key).is_err());
        assert!(open_with_key(&elsewhere, &key).is_err());
    }

    #[test]
    fn the_default_folder_is_private_and_not_synced() {
        let temporary = tempfile::tempdir().unwrap();
        let folder = folder_in(temporary.path()).unwrap();
        assert!(folder.is_dir());
        assert_eq!(folder_in(temporary.path()).unwrap(), folder);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&folder).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }

        for name in [
            "OneDrive",
            "OneDrive - Example",
            "Dropbox (Personal)",
            "Mobile Documents",
            "CloudStorage",
        ] {
            let synced = temporary.path().join(name);
            fs::create_dir(&synced).unwrap();
            assert!(matches!(folder_in(&synced), Err(Error::Refused(_))));
            #[cfg(unix)]
            {
                let link = temporary.path().join(format!("link to {name}"));
                std::os::unix::fs::symlink(&synced, &link).unwrap();
                assert!(matches!(folder_in(&link), Err(Error::Refused(_))));
            }
        }
    }

    #[test]
    fn changed_and_cut_files_are_damaged() {
        let key = Key::random();
        let good = encode(&key, &contents(2)).unwrap();
        assert!(decode(&key, &good).is_ok());
        let places = (0..HEADER_SIZE + 40)
            .step_by(3)
            .chain((HEADER_SIZE..good.len()).step_by(good.len() / 40))
            .chain([good.len() - 1, good.len() - 40]);
        for place in places {
            let mut changed = good.clone();
            changed[place] ^= 1;
            if place != MARK.len() {
                assert!(matches!(decode(&key, &changed), Err(Error::Damaged(_))));
            }
            // By someone who knows the format. Changes to the checksum itself are undone here.
            if place < good.len() - CHECKSUM_SIZE {
                assert!(decode(&key, &with_new_checksum(changed)).is_err());
            }
            assert!(decode(&key, &good[..place]).is_err());
            assert!(decode(&key, &with_new_checksum(good[..place].to_vec())).is_err());
        }
        assert!(decode(&key, &[&good[..], &[0]].concat()).is_err());

        for version in [0, VERSION + 1] {
            let mut other = good.clone();
            other[MARK.len()] = version;
            let result = decode(&key, &with_new_checksum(other));
            assert!(matches!(result, Err(Error::Unsupported(_))));
        }
    }

    #[test]
    fn huge_files_are_refused() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("huge");
        let file = fs::File::create(&path).unwrap();
        file.set_len(LARGEST_FILE + 1).unwrap();
        assert!(open_with_key(&path, &Key::random()).is_err());
    }

    proptest! {
        #[test]
        fn random_bytes_never_open(data in prop::collection::vec(any::<u8>(), 0..400)) {
            let key = Key::random();
            prop_assert!(decode(&key, &data).is_err());
            let marked = [MARK, &[VERSION][..], &data].concat();
            prop_assert!(decode(&key, &marked).is_err());
            prop_assert!(decode(&key, &with_new_checksum(marked)).is_err());

            // Even with the right key, such as from a faulty version of this program.
            let salt = [7; SALT_SIZE];
            let stamp = [0; STAMP_SIZE];
            let context = [CONTEXT, &stamp].concat();
            let sealed = crypto::seal_padded(&contents_key(&key, &salt), &context, &data, 64);
            let check = key_check(&key, &salt);
            let body = [MARK, &[VERSION][..], &salt, check.bytes(), &stamp, &sealed, &[0; 32]];
            let body = body.concat();
            let _ = decode(&key, &with_new_checksum(body));
        }
    }
}
