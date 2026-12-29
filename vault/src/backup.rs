//! Encrypted backups in a folder on the same computer.
//!
//! A thief who copies a backup can try to break it for years, so it is encrypted with a key of 256
//! random bits, and never with anything that comes from the master password. Only the recovery
//! code opens it.
//!
//! A file has a mark with the version, a random salt, a key check, an encrypted stamp, the encrypted
//! contents, and a checksum of all that. The stamp has the number and the time of the backup. The
//! key check and the keys for the stamp and the contents come from the backup key and the salt, and
//! none says anything about another. The checksum tells damage by accident from a wrong code;
//! changes on purpose are caught by the encryption.
//!
//! Anyone who can write to the folder can give a file any name. So a name is only a hint for the
//! person, and everything here goes by the stamps that the backup key opens. They are at the start
//! of the files, so looking at all of them is quick.

use std::cmp::Reverse;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::crypto::OVERHEAD;
use crate::model::{Contents, Entry};
use crate::recovery::RecoveryCode;
use crate::secret::{KEY_SIZE, Key};
use crate::store::take_array;
use crate::{Error, Result, crypto, files};

/// How many backups are kept in any case, and for how many days the last one of the day.
const KEEP: usize = 5;
const KEEP_DAYS: usize = 7;
const MARK: &[u8; 8] = b"RBBACKUP";
const VERSION: u8 = 1;
const CONTEXT: &[u8] = b"backup 1: contents\0";
const STAMP: &[u8] = b"backup 1: number and time";
const SALT_SIZE: usize = 32;
const STAMP_SIZE: usize = 8 + 8 + OVERHEAD;
const HEADER_SIZE: usize = MARK.len() + 1 + SALT_SIZE + KEY_SIZE + STAMP_SIZE;
const CHECKSUM_SIZE: usize = 32;
pub(crate) const NOT_CONFIRMED: &str = "this deletes what is left from before a vault was restored";
const CUT_OFF: Error = Error::Damaged("the backup was cut off");
/// The size of a file only says how many of these it fills, which is one for nearly everyone.
const PADDING_STEP: usize = 1024 * 1024;
const MOST_CONTENTS: usize = 64 * PADDING_STEP;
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
    salt: [u8; SALT_SIZE],
}

impl Backup {
    pub fn is_copy_of(&self, other: &Self) -> bool {
        self.salt == other.salt
    }
}

/// What [`look`] found.
#[derive(Debug, Default)]
pub struct Found {
    /// Those that the backup key opens, the newest first. Copies come right after the backup that
    /// still has its name.
    pub own: Vec<Backup>,
    /// Those of a code that this vault doesn't know. Nobody can tell without it what is in them.
    unknown: Vec<PathBuf>,
    /// Some files with the name of a backup can't be read, at least for now.
    pub has_unreadable: bool,
}

impl Found {
    /// Backups of codes that this vault doesn't know, unless their names say that they were made
    /// before `since`.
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
/// row can't push out everything from before. All up to `kept_up_to` stay too.
///
/// Only backups that open are counted, or removed. Those of another key belong to another vault or
/// code, and may be all that is left of it. Damaged ones may still be of use to somebody, and the
/// vault didn't name those that were renamed.
pub fn write(folder: &Path, backup_key: &Key, contents: &Contents) -> Result<PathBuf> {
    let path = add(folder, backup_key, contents)?;
    // The new backup is fine even if an old one can't be removed now. The next one tries again.
    let _ = remove_old(folder, backup_key, contents.kept_up_to);
    Ok(path)
}

fn remove_old(folder: &Path, backup_key: &Key, kept_up_to: Option<u64>) -> Result<()> {
    let mut days = Vec::new();
    let mut count = 0;
    for backup in look(folder, backup_key, &[])?.own {
        let is_kept = kept_up_to.is_some_and(|last| backup.number <= last);
        if is_kept || backup.is_renamed || open_with_key(&backup.path, backup_key).is_err() {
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
    remove_made_with(folder, &[], None)
}

/// Makes a backup, and then removes all others that were made with this key, for items that must
/// not stay in old ones. If this fails, old backups may still be there.
///
/// Refused while there is a `kept_up_to`: see [`crate::setup::confirm_restore`].
pub fn purge(folder: &Path, backup_key: &Key, contents: &Contents) -> Result<PathBuf> {
    if contents.kept_up_to.is_some() {
        return Err(Error::Refused(NOT_CONFIRMED));
    }
    let path = add(folder, backup_key, contents)?;
    remove_made_with(folder, std::slice::from_ref(backup_key), Some(&path))?;
    Ok(path)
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
    let mut found = Found::default();
    for path in files_in(folder)? {
        let name = name_of(&path);
        if is_left_over(&name) {
            continue;
        }
        let Ok(start) = read_start(&path) else {
            found.has_unreadable |= parse_name(&name).is_some();
            continue;
        };
        let Ok(header) = split_header(&start) else {
            continue;
        };
        if header.fits(backup_key) {
            found.own.extend(header.describe(path, backup_key));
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

/// What the stamp of one backup says. [`Error::WrongKey`] means that it is for another code.
pub fn describe(path: &Path, backup_key: &Key) -> Result<Backup> {
    let start = read_start(path)?;
    let header = split_header(&start)?;
    if !header.fits(backup_key) {
        return Err(Error::WrongKey);
    }
    header.describe(path.to_owned(), backup_key)
}

/// Opens a backup. [`Error::WrongKey`] means that it is for another code.
pub fn open(path: &Path, code: &RecoveryCode) -> Result<Contents> {
    open_with_key(path, &code.backup_key())
}

/// Whether the newest backup of [`look`] has exactly these items.
pub fn is_current(newest: Option<&Backup>, backup_key: &Key, items: &[Entry]) -> bool {
    newest.is_some_and(|newest| {
        !newest.is_renamed
            && open_with_key(&newest.path, backup_key).is_ok_and(|it| it.items == items)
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
fn add(folder: &Path, backup_key: &Key, contents: &Contents) -> Result<PathBuf> {
    match check_folder(folder) {
        Err(Error::NotFound) => {}
        result => result?,
    }
    files::make_private_folder(folder)?;
    let own = look(folder, backup_key, &[])?.own;
    // Goes up even if the clock goes back.
    let last = own.first().map(|it| it.number).max(contents.kept_up_to);
    let number = last.map_or(0, |last| last.saturating_add(1));
    let number = number.max(contents.made);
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
    match check_folder(folder) {
        Err(Error::NotFound) => return Ok(Vec::new()),
        result => result?,
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

/// Removes all backups that were made with one of these keys, whatever their names are, except the
/// one at `kept`, and what a crash left behind. Tries all before it fails.
pub fn remove_made_with(folder: &Path, keys: &[Key], kept: Option<&Path>) -> Result<()> {
    let mut result = Ok(());
    for path in files_in(folder)? {
        let name = name_of(&path);
        let is_unwanted = match read_start(&path) {
            _ if is_left_over(&name) => true,
            // The rest of it may be damaged, but these keys still open what is left.
            Ok(start) => {
                split_header(&start).is_ok_and(|header| keys.iter().any(|key| header.fits(key)))
            }
            Err(error) => {
                if parse_name(&name).is_some() {
                    result = Err(error);
                }
                false
            }
        };
        if is_unwanted
            && kept != Some(&path)
            && let Err(error) = fs::remove_file(&path)
        {
            result = Err(error.into());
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

    fn describe(&self, path: PathBuf, backup_key: &Key) -> Result<Backup> {
        let stamp = crypto::open(&stamp_key(backup_key, self.salt), STAMP, self.stamp)
            .map_err(|_| Error::Damaged("the start of the backup"))?;
        let mut rest = stamp.reveal();
        let number = u64::from_le_bytes(take_array(&mut rest)?);
        let made = u64::from_le_bytes(take_array(&mut rest)?);
        Ok(Backup {
            is_renamed: name_of(&path) != new_name(number, made, self.salt),
            path,
            made,
            number,
            salt: *self.salt,
        })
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
fn encode(
    backup_key: &Key,
    contents: &Contents,
    number: u64,
    salt: &[u8; SALT_SIZE],
) -> Result<Vec<u8>> {
    let unexpected = |_| Error::Refused("the contents can't be written");
    let size = postcard::experimental::serialized_size(contents).map_err(unexpected)?;
    if size > MOST_CONTENTS {
        return Err(Error::Refused("too much for a backup"));
    }
    let mut plain = Zeroizing::new(vec![0; size]);
    postcard::to_slice(contents, &mut plain).map_err(unexpected)?;

    let stamp = [number.to_le_bytes(), contents.made.to_le_bytes()].concat();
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

pub fn open_with_key(path: &Path, backup_key: &Key) -> Result<Contents> {
    decode(backup_key, &files::read(path, LARGEST_FILE)?)
}

fn decode(backup_key: &Key, data: &[u8]) -> Result<Contents> {
    let (header, sealed) = check(backup_key, data)?;
    let key = contents_key(backup_key, header.salt);
    let plain = crypto::open_padded(&key, &[CONTEXT, header.stamp].concat(), sealed)
        .map_err(|_| Error::Damaged("the contents of the backup"))?;
    match postcard::take_from_bytes(plain.reveal()) {
        Ok((contents, [])) => Ok(contents),
        _ => Err(Error::Damaged("the contents of the backup")),
    }
}

/// Makes sure that a backup is whole and fits the key. Returns the encrypted contents too.
fn check<'a>(backup_key: &Key, data: &'a [u8]) -> Result<(Header<'a>, &'a [u8])> {
    let header = split_header(data)?;
    let (body, checksum) = data.split_last_chunk::<CHECKSUM_SIZE>().ok_or(CUT_OFF)?;
    if crypto::sha256(body) != *checksum {
        return Err(Error::Damaged("the backup was changed or cut off"));
    }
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
    use crate::model::{Item, Login};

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

    fn made_at(made: u64) -> Contents {
        Contents {
            made,
            ..contents(1)
        }
    }

    fn encode(key: &Key, contents: &Contents) -> Result<Vec<u8>> {
        super::encode(key, contents, 1, &crypto::random_array())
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
    fn files_say_nothing_about_the_contents() {
        let key = Key::random();
        let empty = encode(&key, &contents(0)).unwrap();
        let full = encode(&key, &contents(1000)).unwrap();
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
        assert!(!is_current(own.first(), &key, &contents(1).items));

        let new = write(folder.path(), &key, &made_at(1)).unwrap();
        assert!(paths[1..].iter().all(|path| path.exists()) && !paths[0].exists());
        assert_eq!(names(folder.path()).len(), 3 * KEEP);
        let own = look(folder.path(), &key, &[]).unwrap().own;
        assert_eq!(own[0].path, new);
        let items = open_with_key(&new, &key).unwrap().items;
        assert!(is_current(own.first(), &key, &items));
        // The newest one under another name isn't good enough.
        fs::rename(&new, folder.path().join(some_name())).unwrap();
        let own = look(folder.path(), &key, &[]).unwrap().own;
        assert!(!is_current(own.first(), &key, &items));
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
    fn purging_leaves_one_backup() {
        let folder = tempfile::tempdir().unwrap();
        let old = RecoveryCode::generate();
        for _ in 0..3 {
            write(folder.path(), &old.backup_key(), &contents(2)).unwrap();
        }
        let purged = purge(folder.path(), &old.backup_key(), &contents(1)).unwrap();
        assert_eq!(names(folder.path()).len(), 1);
        assert_eq!(open(&purged, &old).unwrap().items.len(), 1);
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
        purge(folder.path(), &own.backup_key(), &contents(1)).unwrap();
        assert_eq!(names(folder.path()).len(), 3);
        assert_eq!(open(&old, &other).unwrap().items.len(), 2);
        assert!(newer.exists());

        remove_made_with(folder.path(), &[Key::random(), other.backup_key()], None).unwrap();
        assert!(!old.exists());
        assert_eq!(names(folder.path()).len(), 2);
    }

    #[test]
    fn purging_removes_damaged_ones_too() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let old = write(folder.path(), &key, &contents(1)).unwrap();
        let mut data = fs::read(&old).unwrap();
        data.truncate(HEADER_SIZE + 100);
        fs::write(&old, data).unwrap();
        assert!(open_with_key(&old, &key).is_err());
        let new = purge(folder.path(), &key, &contents(1)).unwrap();
        assert!(!old.exists() && open_with_key(&new, &key).is_ok());
    }

    #[test]
    fn backups_from_before_a_restore_stay() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let old = write(folder.path(), &key, &contents(3)).unwrap();
        let mut restored = contents(1);
        restored.kept_up_to = Some(describe(&old, &key).unwrap().number);
        for _ in 0..KEEP + 2 {
            write(folder.path(), &key, &restored).unwrap();
        }
        assert!(old.exists());
        assert_eq!(names(folder.path()).len(), KEEP + 1);
        let refused = purge(folder.path(), &key, &restored);
        assert!(matches!(refused, Err(Error::Refused(_))) && old.exists());
        assert_eq!(names(folder.path()).len(), KEEP + 1);
        restored.kept_up_to = None;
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
        // Nobody may be told that it's gone.
        assert!(purge(folder.path(), &key, &contents(1)).is_err());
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
        assert!(purge(&folder, &key, &too_much).is_err());
        assert_eq!(names(&folder), before);

        // A file in place of the folder.
        let file = temporary.path().join("file");
        fs::write(&file, "stays").unwrap();
        assert!(write(&file, &key, &contents(1)).is_err());
        assert!(purge(&file, &key, &contents(1)).is_err());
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
            assert!(purge(&folder, &key, &contents(1)).is_err());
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
