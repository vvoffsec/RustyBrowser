//! Encrypted backups in a folder on the same computer.
//!
//! A thief who copies a backup can try to break it for years, so it is encrypted with a key of 256
//! random bits, and never with anything that comes from the master password. Only the recovery
//! code opens it.
//!
//! A file has a mark with the version, a random salt, a key check, the encrypted contents, and a
//! checksum of all that. Both the key check and the key for the contents come from the backup key
//! and the salt, and neither says anything about the other. The checksum tells damage by accident
//! from a wrong code; changes on purpose are caught by the encryption.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::model::{Contents, Entry, now};
use crate::recovery::RecoveryCode;
use crate::secret::{KEY_SIZE, Key};
use crate::{Error, Result, crypto, files};

/// How many backups are kept in any case, and for how many days the last one of the day.
const KEEP: usize = 5;
const KEEP_DAYS: usize = 7;
const MARK: &[u8; 7] = b"RBVAULT";
const VERSION: u8 = 1;
const CONTEXT: &[u8] = b"backup 1";
const SALT_SIZE: usize = 32;
const HEADER_SIZE: usize = MARK.len() + 1 + SALT_SIZE + KEY_SIZE;
const CHECKSUM_SIZE: usize = 32;
pub(crate) const NOT_CONFIRMED: &str = "this deletes what is left from before a vault was restored";
const CUT_OFF: Error = Error::Damaged("the backup was cut off");
/// The size of a file only says how many of these it fills, which is one for nearly everyone.
const PADDING_STEP: usize = 1024 * 1024;
const MOST_CONTENTS: usize = 64 * PADDING_STEP;
const LARGEST_FILE: u64 = (MOST_CONTENTS + 2 * PADDING_STEP) as u64;

const NAME_START: &str = "backup-";
const NAME_END: &str = ".rbvault";
/// Digits for each of the two numbers in a name, always all of them, so that names sort.
const DIGITS: usize = 12;
/// Hexadecimal digits after them, in case two folders with backups are put together.
const RANDOM_DIGITS: usize = 8;

/// A backup file that was found. It may still turn out to be damaged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    /// Seconds since 1970, from the name. The clock may have been wrong.
    pub made: u64,
    /// Goes up with each backup, whatever the clock says.
    order: u64,
}

impl Backup {
    pub fn name(&self) -> String {
        name_of(&self.path)
    }

    /// Whether this was made after the backup at `path`, which may be a copy from elsewhere.
    /// `made` is what that one says inside, in case somebody renamed it.
    pub fn is_newer_than(&self, path: &Path, made: u64) -> bool {
        parse_name(&name_of(path)).map_or(self.made >= made, |(order, _)| self.order > order)
    }
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Makes a backup, and removes old ones once it is sure that this one opens. The newest five stay,
/// and the last one of each of the last seven days that have any, so that a few bad changes in a
/// row can't push out everything from before. Those in `kept_backups` stay too.
///
/// Backups made with another key always stay. They belong to another vault or code, and may be
/// all that is left of it.
pub fn write(folder: &Path, backup_key: &Key, contents: &Contents) -> Result<PathBuf> {
    let path = add(folder, backup_key, contents)?;
    // The new backup is fine even if an old one can't be removed now. The next one tries again.
    let _ = list(folder).and_then(|backups| {
        let mut kept = contents.kept_backups.clone();
        kept.push(name_of(&path));
        let mut own = Vec::new();
        for backup in backups {
            match made_with(&backup.path, backup_key) {
                Ok(true) => own.push(backup),
                Ok(false) => {}
                // It may be readable again in a moment, and nobody has decided about it then.
                Err(_) => kept.push(backup.name()),
            }
        }
        kept.extend(to_keep(&own));
        remove_made_with(folder, std::slice::from_ref(backup_key), &kept)
    });
    Ok(path)
}

/// Makes a backup, and then removes all others that were made with this key, for items that must
/// not stay in old ones. If this fails, old backups may still be there.
///
/// Refused while there are `kept_backups`: see [`crate::setup::confirm_restore`].
pub fn purge(folder: &Path, backup_key: &Key, contents: &Contents) -> Result<PathBuf> {
    if !contents.kept_backups.is_empty() {
        return Err(Error::Refused(NOT_CONFIRMED));
    }
    let path = add(folder, backup_key, contents)?;
    remove_made_with(folder, std::slice::from_ref(backup_key), &[name_of(&path)])?;
    Ok(path)
}

/// Which of these stay. They are sorted from new to old.
fn to_keep(backups: &[Backup]) -> Vec<String> {
    let mut days = Vec::new();
    let mut kept = Vec::new();
    for (place, backup) in backups.iter().enumerate() {
        let day = backup.made / (24 * 60 * 60);
        let is_last_of_day = !days.contains(&day);
        if is_last_of_day {
            days.push(day);
        }
        if place < KEEP || is_last_of_day && days.len() <= KEEP_DAYS {
            kept.push(backup.name());
        }
    }
    kept
}

/// All backups in a folder, newest first. Other files are ignored.
pub fn list(folder: &Path) -> Result<Vec<Backup>> {
    match check_folder(folder) {
        Err(Error::NotFound) => return Ok(Vec::new()),
        result => result?,
    }
    let mut backups = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if let Some((order, made)) = entry.file_name().to_str().and_then(parse_name)
            && entry.file_type()?.is_file()
        {
            backups.push(Backup {
                path: entry.path(),
                made,
                order,
            });
        }
    }
    backups.sort_by(|one, other| other.path.cmp(&one.path));
    Ok(backups)
}

/// Opens a backup. [`Error::WrongKey`] means that it is for another code.
pub fn open(path: &Path, code: &RecoveryCode) -> Result<Contents> {
    open_with_key(path, &code.backup_key())
}

/// Whether the newest backup was made with this key and has exactly these items.
pub fn is_current(folder: &Path, backup_key: &Key, items: &[Entry]) -> Result<bool> {
    let backups = list(folder)?;
    let newest = backups
        .first()
        .map(|it| open_with_key(&it.path, backup_key));
    Ok(newest.is_some_and(|contents| contents.is_ok_and(|contents| contents.items == items)))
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
    let data = encode(backup_key, contents)?;
    let path = folder.join(new_name(list(folder)?.first(), now())?);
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

/// A name that sorts after the newest one, whatever the clock says. The real time comes second,
/// so that one backup from a wrong clock doesn't make all later ones look like the same day.
fn new_name(newest: Option<&Backup>, now: u64) -> Result<String> {
    let order = newest.map_or(now, |newest| now.max(newest.order.saturating_add(1)));
    let random = u32::from_le_bytes(crypto::random_array());
    let name =
        format!("{NAME_START}{order:0DIGITS$}-{now:0DIGITS$}-{random:0RANDOM_DIGITS$x}{NAME_END}");
    if parse_name(&name) != Some((order, now)) {
        return Err(Error::Refused(
            "a backup has an impossible time in its name",
        ));
    }
    Ok(name)
}

/// The order and the time in the name of a backup, or nothing if it's another file.
fn parse_name(name: &str) -> Option<(u64, u64)> {
    let rest = name.strip_prefix(NAME_START)?.strip_suffix(NAME_END)?;
    let (order, rest) = rest.split_once('-')?;
    let (time, random) = rest.split_once('-')?;
    let number = |text: &str| {
        let is_right = text.len() == DIGITS && text.bytes().all(|byte| byte.is_ascii_digit());
        if is_right { text.parse().ok() } else { None }
    };
    let is_right = random.len() == RANDOM_DIGITS
        && random
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if is_right {
        Some((number(order)?, number(time)?))
    } else {
        None
    }
}

/// Removes the backups that were made with one of these keys, except those in `kept`, and what a
/// crash left behind. Tries all before it fails.
pub fn remove_made_with(folder: &Path, keys: &[Key], kept: &[String]) -> Result<()> {
    let mut result = Ok(());
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let (name, path) = (entry.file_name(), entry.path());
        let Some(name) = name.to_str() else { continue };
        // Only backups that were never finished have this at the end.
        let is_left_over =
            (name.strip_suffix(".new")).is_some_and(|name| parse_name(name).is_some());
        let is_backup = parse_name(name).is_some() && !kept.iter().any(|kept| kept == name);
        if !(is_left_over || is_backup) || !entry.file_type()?.is_file() {
            continue;
        }
        let is_unwanted = if is_left_over {
            Ok(true)
        } else {
            (keys.iter()).try_fold(false, |found, key| Ok(found || made_with(&path, key)?))
        };
        match is_unwanted {
            Ok(false) => {}
            Ok(true) => {
                if let Err(error) = fs::remove_file(&path) {
                    result = Err(error.into());
                }
            }
            Err(error) => result = Err(error),
        }
    }
    // So that they don't come back after a power cut.
    files::sync_folder_of(&folder.join("any"))?;
    result
}

/// Whether a backup was made with this key. The rest of it may still be damaged.
fn made_with(path: &Path, backup_key: &Key) -> Result<bool> {
    let mut start = Vec::with_capacity(HEADER_SIZE);
    File::open(path)?
        .take(HEADER_SIZE as u64)
        .read_to_end(&mut start)?;
    Ok(split_header(&start).is_ok_and(|header| header.fits(backup_key)))
}

/// The part before the encrypted contents.
struct Header<'a> {
    salt: &'a [u8; SALT_SIZE],
    key_check: &'a [u8; KEY_SIZE],
}

impl Header<'_> {
    fn fits(&self, backup_key: &Key) -> bool {
        key_check(backup_key, self.salt) == Key::take(&mut self.key_check.clone())
    }
}

fn key_check(backup_key: &Key, salt: &[u8]) -> Key {
    backup_key.combine(salt, "backup: key check")
}

fn contents_key(backup_key: &Key, salt: &[u8]) -> Key {
    backup_key.combine(salt, "backup: contents")
}

fn encode(backup_key: &Key, contents: &Contents) -> Result<Vec<u8>> {
    let unexpected = |_| Error::Refused("the contents can't be written");
    let size = postcard::experimental::serialized_size(contents).map_err(unexpected)?;
    if size > MOST_CONTENTS {
        return Err(Error::Refused("too much for a backup"));
    }
    let mut plain = Zeroizing::new(vec![0; size]);
    postcard::to_slice(contents, &mut plain).map_err(unexpected)?;

    let salt: [u8; SALT_SIZE] = crypto::random_array();
    let sealed = crypto::seal_padded(
        &contents_key(backup_key, &salt),
        CONTEXT,
        &plain,
        PADDING_STEP,
    );
    let mut data = [
        MARK,
        &[VERSION][..],
        &salt,
        key_check(backup_key, &salt).bytes(),
        &sealed,
    ]
    .concat();
    let checksum = crypto::sha256(&data);
    data.extend_from_slice(&checksum);
    Ok(data)
}

pub fn open_with_key(path: &Path, backup_key: &Key) -> Result<Contents> {
    // Reading a pipe or a device could wait forever.
    if !fs::metadata(path)?.is_file() {
        return Err(Error::Refused("a backup has to be a file"));
    }
    decode(backup_key, &files::read(path, LARGEST_FILE)?)
}

fn decode(backup_key: &Key, data: &[u8]) -> Result<Contents> {
    let (salt, sealed) = check(backup_key, data)?;
    let plain = crypto::open_padded(&contents_key(backup_key, salt), CONTEXT, sealed)
        .map_err(|_| Error::Damaged("the contents of the backup"))?;
    match postcard::take_from_bytes(plain.reveal()) {
        Ok((contents, [])) => Ok(contents),
        _ => Err(Error::Damaged("the contents of the backup")),
    }
}

/// Makes sure that a backup is whole and fits the key. Returns the salt and the encrypted contents.
fn check<'a>(backup_key: &Key, data: &'a [u8]) -> Result<(&'a [u8], &'a [u8])> {
    let header = split_header(data)?;
    let (body, checksum) = data.split_last_chunk::<CHECKSUM_SIZE>().ok_or(CUT_OFF)?;
    if crypto::sha256(body) != *checksum {
        return Err(Error::Damaged("the backup was changed or cut off"));
    }
    let sealed = body.get(HEADER_SIZE..).ok_or(CUT_OFF)?;
    if !header.fits(backup_key) {
        return Err(Error::WrongKey);
    }
    Ok((header.salt, sealed))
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
    let key_check = rest.first_chunk().ok_or(CUT_OFF)?;
    Ok(Header { salt, key_check })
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
        let left_over = format!("{}.new", new_name(None, 1).unwrap());
        fs::write(folder.path().join(left_over), "from a crash").unwrap();

        // All within a second or two.
        let mut paths: Vec<_> = (0..7)
            .map(|items| write(folder.path(), &key, &contents(items)).unwrap())
            .collect();
        assert!(paths.is_sorted());
        paths.reverse();
        let backups = list(folder.path()).unwrap();
        assert!(backups.iter().map(|it| &it.path).eq(&paths[..KEEP]));
        assert!(backups.is_sorted_by(|one, other| one.order > other.order));
        let made = backups[0].made;
        assert!(backups[0].is_newer_than(&backups[1].path, made + 1));
        assert!(!backups[1].is_newer_than(&backups[0].path, 0));
        // Somebody gave it another name.
        assert!(backups[0].is_newer_than(Path::new("mine"), made));
        assert!(!backups[0].is_newer_than(Path::new("mine"), made + 1));
        for (backup, items) in backups.iter().zip([6, 5, 4, 3, 2]) {
            let opened = open_with_key(&backup.path, &key).unwrap();
            assert_eq!(opened.items.len(), items);
        }
        assert_eq!(names(folder.path()).len(), KEEP + 1);
    }

    #[test]
    fn names_sort_even_if_the_clock_goes_back() {
        let backup = |order| Backup {
            path: PathBuf::new(),
            made: 1,
            order,
        };
        let numbers = |newest: Option<u64>, now| {
            let name = new_name(newest.map(backup).as_ref(), now)?;
            Ok::<_, Error>(parse_name(&name).unwrap())
        };
        assert_eq!(numbers(None, 100).unwrap(), (100, 100));
        assert_eq!(numbers(Some(50), 100).unwrap(), (100, 100));
        assert_eq!(numbers(Some(100), 100).unwrap(), (101, 100));
        assert_eq!(numbers(Some(5000), 100).unwrap(), (5001, 100));
        assert!(numbers(Some(999_999_999_999), 100).is_err());
        assert!(numbers(None, u64::MAX).is_err());
        assert_ne!(new_name(None, 100).unwrap(), new_name(None, 100).unwrap());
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
        let newer = folder.path().join(new_name(None, 5).unwrap());
        fs::write(&newer, data).unwrap();
        for _ in 0..KEEP + 2 {
            write(folder.path(), &own.backup_key(), &contents(1)).unwrap();
        }
        assert_eq!(names(folder.path()).len(), KEEP + 2);
        purge(folder.path(), &own.backup_key(), &contents(1)).unwrap();
        assert_eq!(names(folder.path()).len(), 3);
        assert_eq!(open(&old, &other).unwrap().items.len(), 2);
        assert!(newer.exists());

        remove_made_with(folder.path(), &[Key::random(), other.backup_key()], &[]).unwrap();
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
        restored.kept_backups = vec![name_of(&old)];
        for _ in 0..KEEP + 2 {
            write(folder.path(), &key, &restored).unwrap();
        }
        assert!(old.exists());
        assert_eq!(names(folder.path()).len(), KEEP + 1);
        let refused = purge(folder.path(), &key, &restored);
        assert!(matches!(refused, Err(Error::Refused(_))) && old.exists());
        assert_eq!(names(folder.path()).len(), KEEP + 1);
        restored.kept_backups.clear();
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
        if File::open(&old).is_ok() {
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

    #[test]
    fn a_wrong_clock_does_not_end_the_daily_backups() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let data = encode(&key, &contents(1)).unwrap();
        let day = 24 * 60 * 60;
        let mut names = Vec::new();
        // The clock is wrong for the first one, and once more in the other direction.
        let days = [90_000, 1, 20_000, 20_001, 20_002, 20_003, 20_004, 20_005];
        for time in days
            .iter()
            .flat_map(|number| [number * day, number * day + 1])
        {
            let newest = list(folder.path()).unwrap().into_iter().next();
            let name = new_name(newest.as_ref(), time).unwrap();
            fs::write(folder.path().join(&name), &data).unwrap();
            names.push(name);
        }
        assert!(names.is_sorted());
        let kept = to_keep(&list(folder.path()).unwrap());
        let kept_days = |number: u64| {
            kept.iter()
                .any(|name| parse_name(name).unwrap().1 / day == number)
        };
        assert!((20_000..=20_005).all(kept_days));
        // The new one is always first, so it always stays.
        let new = write(folder.path(), &key, &contents(1)).unwrap();
        assert_eq!(list(folder.path()).unwrap()[0].path, new);
    }

    #[test]
    fn quick_changes_leave_older_days() {
        let folder = tempfile::tempdir().unwrap();
        let key = Key::random();
        let data = encode(&key, &contents(1)).unwrap();
        let day = 24 * 60 * 60;
        let today = now() / day;
        // Two on each of nine days, with a gap.
        let mut old: Vec<_> = (0..9)
            .flat_map(|number| [1, 2].map(|time| (today - 20 + number) * day + time))
            .collect();
        for time in &old {
            fs::write(folder.path().join(new_name(None, *time).unwrap()), &data).unwrap();
        }
        for _ in 0..8 {
            write(folder.path(), &key, &contents(1)).unwrap();
        }
        // Midnight during this test would only move the oldest one out.
        old.retain(|time| time % day == 2);
        let made: Vec<_> = (list(folder.path()).unwrap().iter())
            .map(|it| it.made)
            .collect();
        assert!(made[..KEEP].iter().all(|time| time / day >= today));
        let older: Vec<_> = made.into_iter().filter(|time| time / day < today).collect();
        old.reverse();
        assert!(older.len() >= KEEP_DAYS - 2 && older.len() < KEEP_DAYS);
        assert_eq!(older, old[..older.len()]);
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
        let inside = elsewhere.join(new_name(None, 5).unwrap());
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
            let sealed = crypto::seal_padded(&contents_key(&key, &salt), CONTEXT, &data, 64);
            let check = key_check(&key, &salt);
            let body = [MARK, &[VERSION][..], &salt, check.bytes(), &sealed, &[0; 32]].concat();
            let _ = decode(&key, &with_new_checksum(body));
        }
    }
}
