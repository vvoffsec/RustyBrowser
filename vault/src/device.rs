//! The device secret: random bytes that stay on this computer. The vault file can't be opened
//! without them, so a copy of that file alone is worth nothing, even with the master password.
//!
//! The file holds a magic, a version, how the secret is protected, the protected secret, and a
//! checksum of all that. The checksum is there to tell damage from a wrong computer. It doesn't
//! stop anyone from changing the file, but a changed secret only makes the vault stay closed.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use zeroize::Zeroizing;

use crate::crypto::sha256;
use crate::secret::Key;
use crate::{Error, Result, files};

#[cfg_attr(windows, path = "device/windows.rs")]
#[cfg_attr(not(windows), path = "device/file_only.rs")]
mod system;

/// In the folder of the vault.
pub const FILE_NAME: &str = "device-secret";
/// What [`seal_again`] has replaced. A power cut may take the chip's new key, but not this file. It
/// begins with the hash of the file that took its place, and only stands in for that one, or if there
/// is none.
const KEPT: &str = "device-secret.before";
const MAGIC: &[u8; 8] = b"RB-DEVIC";
/// Version 1 had no [`Protection::Chip`].
const VERSION: u8 = 2;
const CHECKSUM_SIZE: usize = 32;
pub type Hash = [u8; CHECKSUM_SIZE];
/// Far more than any kind of protection needs.
const LARGEST_FILE: u64 = 16 * 1024;
const LARGEST_KEPT: u64 = LARGEST_FILE + CHECKSUM_SIZE as u64;

/// Held for every change of the file, because [`upgrade`] runs beside everything else. Other
/// programs are kept away by the lock of the folder.
static CHANGING: Mutex<()> = Mutex::new(());

#[derive(Debug)]
pub struct DeviceSecret {
    pub key: Key,
    pub protection: Protection,
}

/// What keeps the secret on this computer. None of these stops a program that runs as the same
/// person and asks the system the way the vault does. The master password is there for that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Protection {
    /// The security chip (TPM) has to unlock it, with RSA. Written by older vaults: [`upgrade`]
    /// turns it into [`Protection::Chip`].
    ChipAlone = 1,
    /// Windows encrypts it for the person's account (DPAPI). Single copied files are useless,
    /// but a copy of everything that belongs to the account, together with its Windows password,
    /// is enough.
    Account = 2,
    /// Only the permissions of the file protect it. Whoever can copy it has it.
    FileOnly = 3,
    /// Both the security chip and the account have to unlock it. Copied files are useless on another
    /// computer. Quantum computers may break the RSA of the chip one day. Then the account is still
    /// there, which is as strong as the Windows password.
    Chip = 4,
}

/// Reads the device secret. An error never leads to a new one by itself, as the old one may still turn
/// up:
/// - [`Error::NotFound`]: there is none. If there is a vault, its secret is gone.
/// - [`Error::Damaged`]: the file was changed or cut off.
/// - [`Error::WrongKey`]: the file is fine, but comes from another computer or account.
/// - Others may be temporary, such as a security chip that isn't ready.
///
/// The recovery code opens the vault in all these cases. Then it needs a new secret: [`create`].
/// Two vaults must not do this at the same time, so lock the folder first.
pub fn load(folder: &Path) -> Result<DeviceSecret> {
    let path = folder.join(FILE_NAME);
    #[cfg(unix)]
    match make_private(&path) {
        Err(Error::NotFound) => {}
        result => result?,
    }
    let data = match files::read(&path, LARGEST_FILE) {
        // Something has removed it, and any other secret would have taken the kept one away.
        Err(Error::NotFound) => {
            return open(&kept(folder)?.1);
        }
        data => data?,
    };
    open(&data).or_else(|error| {
        // The first error says more about what is wrong.
        kept_for(folder, &data)
            .and_then(|before| open(&before))
            .map_err(|_| error)
    })
}

/// Makes a new device secret, in place of any old one, which is set aside: it may only have failed
/// for now, and nothing else opens the vault that used it. The caller must be about to make a new
/// vault from the contents of that one.
///
/// A security chip can take many seconds for this.
pub fn create(folder: &Path) -> Result<DeviceSecret> {
    Ok(make(folder, false)?.0)
}

/// Like [`create`], but refused if there is one by the time that the new one is ready. The vault that
/// it belongs to may come back too. Also returns what [`give_up`] needs.
pub fn create_first(folder: &Path) -> Result<(DeviceSecret, Hash)> {
    make(folder, true).map_err(|error| match error {
        Error::Refused(_) => Error::Refused("files of a vault have just come back. Try again"),
        error => error,
    })
}

fn make(folder: &Path, is_first: bool) -> Result<(DeviceSecret, Hash)> {
    files::make_private_folder(folder)?;
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    let key = Key::random();
    let (protection, written) = write(folder, &key, is_first)?;
    Ok((DeviceSecret { key, protection }, written))
}

/// Gives the file that [`create_first`] has `written` another name, because the vault that it was for
/// wasn't made. Another file stays: the person's own may be back.
pub fn give_up(folder: &Path, written: &Hash) -> Result<()> {
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    let path = folder.join(FILE_NAME);
    if sha256(&files::read(&path, LARGEST_FILE)?) == *written {
        files::move_aside(&path)?;
    }
    Ok(())
}

/// Whether the next start would get this secret from the file. If the file can't be read just now, that
/// says nothing, so then it's a yes.
pub fn fits(folder: &Path, secret: &DeviceSecret) -> bool {
    let fits = || match load(folder) {
        Ok(found) => found.key == secret.key,
        Err(Error::Io(_)) => true,
        Err(_) => false,
    };
    // Mostly it does, and then nobody has to wait for a change. During one, the two files that `load`
    // reads may not belong together.
    fits() || {
        let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
        fits()
    }
}

/// Writes the secret again, although there is something else in its place. That may belong to another
/// vault, so the person has to agree, and it's only set aside.
pub fn repair(folder: &Path, secret: &mut DeviceSecret) -> Result<()> {
    files::make_private_folder(folder)?;
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    secret.protection = write(folder, &secret.key, false)?.0;
    Ok(())
}

/// Writes the secret again if its file has vanished while the vault runs, because the next start needs
/// it. Never replaces a file, as that may have another secret by now.
///
/// A security chip can take many seconds for this, but only if the file is missing.
pub fn put_back(folder: &Path, secret: &mut DeviceSecret) -> Result<()> {
    let path = folder.join(FILE_NAME);
    let is_there = || match fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    // Mostly it's there, and then nobody has to wait for `upgrade`.
    if is_there()? {
        return Ok(());
    }
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    if is_there()? {
        return Ok(());
    }
    // A new key of the chip could be lost in a power cut, but this one has opened already.
    if let Ok(before) = kept(folder)
        && let Ok(found) = open(&before.1)
        && found.key == secret.key
    {
        files::create_checked(&path, &before.1, |_| Ok(()))?;
        secret.protection = found.protection;
        return Ok(());
    }
    secret.protection = write(folder, &secret.key, true)?.0;
    Ok(())
}

/// Seals the key and writes it to the file, and returns the hash of that. If something is there by
/// then, this is refused if it has to be the first one, and otherwise sets that aside. The caller has to
/// hold [`CHANGING`]. Then [`upgrade`] waits for a slow chip, but nobody else does.
fn write(folder: &Path, key: &Key, is_first: bool) -> Result<(Protection, Hash)> {
    let (protection, sealed) = system::seal(key)?;
    let (path, data) = (folder.join(FILE_NAME), encode(protection, &sealed));
    let check = |written: &[u8]| {
        // Before anything depends on it.
        let (protection, sealed) = decode(written)?;
        if system::unseal(protection, sealed)? != *key {
            return Err(Error::Damaged("the new device secret"));
        }
        Ok(())
    };
    if is_first {
        files::create_checked(&path, &data, check)?;
    } else {
        set_kept_aside(folder)?;
        files::set_aside(&path)?;
        files::replace_checked(&path, &data, check)?;
    }
    Ok((protection, sha256(&data)))
}

/// Comes before another secret takes the place of this one, so that the kept file is never beside one
/// that it doesn't belong to.
fn set_kept_aside(folder: &Path) -> Result<()> {
    let kept = folder.join(KEPT);
    files::set_aside(&kept)?;
    // It may still have its first name too.
    match fs::remove_file(&kept) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Removes the secrets that were set aside, and those that a crash has left.
pub fn remove_old(folder: &Path) -> Result<()> {
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    let results = [KEPT, FILE_NAME].map(|name| {
        let path = folder.join(name);
        files::without_left_over(&path).and(files::remove_old(&path))
    });
    results.into_iter().collect()
}

/// Moves the secret that [`create`] made in the folder `new` to `folder`. The one that was there is
/// set aside.
pub fn put_in_place(new: &Path, folder: &Path) -> Result<()> {
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    set_kept_aside(folder)?;
    files::put_in_place(&new.join(FILE_NAME), &folder.join(FILE_NAME))
}

/// Seals the same secret with the security chip and the account, if that didn't work when it was
/// made, or if an older vault made it. Can take many seconds, so call it on a thread of its own,
/// while the folder is locked.
pub fn upgrade(folder: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        settle(folder, system::uptime(), system::forget)?;
        seal_again(
            folder,
            &[Protection::Account, Protection::ChipAlone],
            system::seal_with_chip,
            system::forget,
        )?;
    }
    #[cfg(not(windows))]
    let _ = folder;
    Ok(())
}

/// Ends what [`seal_again`] began, before it may begin again. If the new file doesn't open, the old one
/// takes its place again. If it does, the old one goes, but only after a later start of the computer:
/// before that, nobody knows whether the chip's key is safely on the disk. If the clock was changed in
/// between, it can go too early, which only matters if a power cut comes right then.
///
/// `forget` gets a new file that didn't open. The chip keeps the key of an old file, because the person
/// may have a copy of the folder from before.
#[cfg_attr(not(windows), allow(dead_code))]
fn settle(folder: &Path, uptime: Duration, forget: impl FnOnce(&[u8])) -> Result<()> {
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = folder.join(KEPT);
    let is_from_earlier_start = match fs::symlink_metadata(&kept) {
        Ok(about) => (about.modified()?.elapsed()).is_ok_and(|age| age > uptime),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let path = folder.join(FILE_NAME);
    let data = files::read(&path, LARGEST_FILE)?;
    if let Ok(DeviceSecret { key, .. }) = open(&data) {
        if !is_kept_for(folder, &data, &key)? {
            return set_kept_aside(folder);
        }
        if is_from_earlier_start {
            fs::remove_file(&kept)?;
        }
        return Ok(());
    }
    // Only if they belong together.
    let before = kept_for(folder, &data).map_err(|_| Error::WrongKey)?;
    open(&before)?;
    files::replace(&path, &before)?;
    let (_, sealed) = decode(&data)?;
    forget(sealed);
    Ok(())
}

/// The hash of the file that has replaced the kept one, and what the kept one was.
fn kept(folder: &Path) -> Result<(Hash, Zeroizing<Vec<u8>>)> {
    let kept = files::read(&folder.join(KEPT), LARGEST_KEPT)?;
    let (replaced_by, before) = kept.split_first_chunk().ok_or(Error::NotFound)?;
    Ok((*replaced_by, Zeroizing::new(before.to_vec())))
}

/// What the file with this `data` has replaced, if that was kept.
fn kept_for(folder: &Path, data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let (replaced_by, before) = kept(folder)?;
    (replaced_by == sha256(data))
        .then_some(before)
        .ok_or(Error::NotFound)
}

/// Whether the kept file has this `key` too, or is what the file with this `data` has replaced. One
/// of another secret may have come back beside a new one, and the person's own vault may need it.
/// Nobody knows if it can't be read just now.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_kept_for(folder: &Path, data: &[u8], key: &Key) -> Result<bool> {
    match kept(folder) {
        Ok((replaced_by, before)) => {
            Ok(replaced_by == sha256(data) || open(&before).is_ok_and(|it| it.key == *key))
        }
        Err(error @ Error::Io(_)) => Err(error),
        Err(_) => Ok(false),
    }
}

// Built everywhere, so that CodeQL reads it, which runs on Linux and without the tests.
#[cfg_attr(not(windows), allow(dead_code))]
fn seal_again(
    folder: &Path,
    from: &[Protection],
    seal: impl FnOnce(&Key) -> Result<(Protection, Zeroizing<Vec<u8>>)>,
    forget: impl FnOnce(&[u8]),
) -> Result<()> {
    let path = folder.join(FILE_NAME);
    let before = files::read(&path, LARGEST_FILE)?;
    let (protection, sealed) = decode(&before)?;
    if !from.contains(&protection) {
        return Ok(());
    }
    // Not under the lock, because nobody should have to wait for a slow chip.
    let key = system::unseal(protection, sealed)?;
    let (protection, sealed) = seal(&key)?;
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    let result = files::read(&path, LARGEST_FILE).and_then(|now| {
        // The person may have restored a backup in the meantime, with a new secret.
        if now != before {
            return Err(Error::Refused("the device secret has changed"));
        }
        if !is_kept_for(folder, &before, &key)? {
            set_kept_aside(folder)?;
        }
        let new = encode(protection, &sealed);
        let kept = Zeroizing::new([&sha256(&new)[..], &before].concat());
        // First, so that there is always one that opens. See `settle` for when it goes.
        files::replace(&folder.join(KEPT), &kept)?;
        files::replace(&path, &new)
    });
    if result.is_err() {
        forget(&sealed);
    }
    result
}

fn open(data: &[u8]) -> Result<DeviceSecret> {
    let (protection, sealed) = decode(data)?;
    Ok(DeviceSecret {
        key: system::unseal(protection, sealed)?,
        protection,
    })
}

/// Backup programs and people sometimes change permissions. That's no reason to lock the person
/// out, so this repairs them. Whoever read the file before then still needs the vault file and
/// the master password.
#[cfg(unix)]
fn make_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let details = std::fs::symlink_metadata(path)?;
    if !details.is_file() {
        return Err(Error::Damaged("the device secret isn't a file"));
    }
    // SAFETY: always succeeds.
    if details.uid() != unsafe { libc::geteuid() } {
        return Err(Error::Refused("the device secret belongs to someone else"));
    }
    if details.mode() & 0o077 != 0 {
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o600))?;
    }
    Ok(())
}

fn encode(protection: Protection, sealed: &[u8]) -> Zeroizing<Vec<u8>> {
    let size = MAGIC.len() + 2 + sealed.len() + CHECKSUM_SIZE;
    let mut data = Zeroizing::new(Vec::with_capacity(size));
    data.extend_from_slice(MAGIC);
    data.extend_from_slice(&[VERSION, protection as u8]);
    data.extend_from_slice(sealed);
    let checksum = sha256(&data);
    data.extend_from_slice(&checksum);
    data
}

fn decode(data: &[u8]) -> Result<(Protection, &[u8])> {
    const DAMAGED: Error = Error::Damaged("the device secret");

    let version = data.strip_prefix(MAGIC).and_then(|rest| rest.first());
    match version {
        Some(1..=VERSION) => {}
        // Damage could look like this as well, but both need the same care.
        Some(&version) if version > VERSION => {
            return Err(Error::Unsupported("a device secret of a newer vault"));
        }
        _ => return Err(DAMAGED),
    }
    let (contents, checksum) = data.split_last_chunk::<CHECKSUM_SIZE>().ok_or(DAMAGED)?;
    if sha256(contents) != *checksum {
        return Err(DAMAGED);
    }
    match contents.get(MAGIC.len() + 1..) {
        Some([1, sealed @ ..]) => Ok((Protection::ChipAlone, sealed)),
        Some([2, sealed @ ..]) => Ok((Protection::Account, sealed)),
        Some([3, sealed @ ..]) => Ok((Protection::FileOnly, sealed)),
        Some([4, sealed @ ..]) => Ok((Protection::Chip, sealed)),
        _ => Err(DAMAGED),
    }
}

fn exact_key(bytes: &[u8]) -> Result<Key> {
    Key::from_slice(bytes).ok_or(Error::Damaged("the size of the device secret"))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::SystemTime;

    use proptest::prelude::*;

    use super::*;
    use crate::secret::KEY_SIZE;

    #[test]
    fn stays_the_same() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().join("new");
        let first = create(&folder).unwrap();
        let again = load(&folder).unwrap();
        assert_eq!(again.key, first.key);
        assert_eq!(again.protection, first.protection);
        assert_eq!(first.protection == Protection::FileOnly, cfg!(not(windows)));

        // Only when asked to, and the old one stays.
        let old = fs::read(folder.join(FILE_NAME)).unwrap();
        assert_ne!(create(&folder).unwrap().key, first.key);
        let mut files = fs::read_dir(&folder).unwrap();
        assert!(files.any(|file| fs::read(file.unwrap().path()).unwrap() == old));
    }

    #[test]
    fn a_missing_file_is_written_again() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let path = folder.join(FILE_NAME);
        let mut secret = create(folder).unwrap();
        fs::remove_file(&path).unwrap();
        {
            let _full = files::full_disk();
            assert!(put_back(folder, &mut secret).is_err());
            assert!(!path.exists());
        }
        put_back(folder, &mut secret).unwrap();
        let again = load(folder).unwrap();
        assert_eq!(again.key, secret.key);
        assert_eq!(again.protection, secret.protection);

        // Whatever is there stays, as it may be the secret that the vault has now.
        let other = create(folder).unwrap();
        put_back(folder, &mut secret).unwrap();
        assert_eq!(load(folder).unwrap().key, other.key);
        fs::write(&path, "broken").unwrap();
        put_back(folder, &mut secret).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"broken");
    }

    /// What was sealed with keys that are deleted now.
    #[derive(Default)]
    struct Forgotten(RefCell<Vec<Vec<u8>>>);

    impl Forgotten {
        fn add(&self) -> impl FnOnce(&[u8]) {
            |sealed| self.0.borrow_mut().push(sealed.to_vec())
        }
    }

    /// Seals with a key of the chip that is gone at the next start.
    fn seal_in_vain(_: &Key) -> Result<(Protection, Zeroizing<Vec<u8>>)> {
        Ok((Protection::Chip, Zeroizing::new(b"in vain".to_vec())))
    }

    fn sealed_in(path: &Path) -> Vec<u8> {
        decode(&fs::read(path).unwrap()).unwrap().1.to_vec()
    }

    /// As if the old file was kept yesterday.
    fn wait_a_day(folder: &Path) {
        let kept = fs::File::options().write(true).open(folder.join(KEPT));
        let yesterday = SystemTime::now() - 24 * HOUR;
        kept.unwrap().set_modified(yesterday).unwrap();
    }

    const HOUR: Duration = Duration::from_secs(60 * 60);

    #[test]
    fn a_lost_key_of_the_chip_loses_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let path = folder.join(FILE_NAME);
        let first = create(folder).unwrap();
        let before = sealed_in(&path);
        let forgotten = Forgotten::default();
        seal_again(folder, &[first.protection], seal_in_vain, forgotten.add()).unwrap();
        assert_eq!(sealed_in(&path), b"in vain");
        let loaded = load(folder).unwrap();
        assert_eq!(loaded.key, first.key);
        assert_eq!(loaded.protection, first.protection);

        // The old file takes its place again, and then the chip can try once more.
        wait_a_day(folder);
        settle(folder, HOUR, forgotten.add()).unwrap();
        assert_eq!(sealed_in(&path), before);
        assert_eq!(*forgotten.0.borrow(), [b"in vain"]);
        seal_again(folder, &[first.protection], seal_in_vain, forgotten.add()).unwrap();
        assert_eq!(load(folder).unwrap().key, first.key);
        settle(folder, HOUR, forgotten.add()).unwrap();
        seal_again(folder, &[first.protection], system::seal, forgotten.add()).unwrap();
        assert_eq!(load(folder).unwrap().key, first.key);
    }

    #[test]
    fn a_kept_file_helps_if_the_new_one_is_gone() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let first = create(folder).unwrap();
        let before = sealed_in(&folder.join(FILE_NAME));
        seal_again(folder, &[first.protection], seal_in_vain, |_| {}).unwrap();
        fs::remove_file(folder.join(FILE_NAME)).unwrap();
        let mut loaded = load(folder).unwrap();
        assert_eq!(loaded.key, first.key);
        put_back(folder, &mut loaded).unwrap();
        // The same bytes as before, and not a new key of the chip. Only Windows can show that, as other
        // systems always write the same.
        assert_eq!(sealed_in(&folder.join(FILE_NAME)), before);
        fs::remove_file(folder.join(KEPT)).unwrap();
        assert_eq!(load(folder).unwrap().key, first.key);
    }

    #[test]
    fn what_a_crash_has_left_goes_with_the_old_secrets() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let first = create(folder).unwrap();
        let path = folder.join(FILE_NAME);
        let left = folder.join(format!("{FILE_NAME}.new"));
        fs::copy(&path, &left).unwrap();
        remove_old(folder).unwrap();
        assert!(!left.exists());
        assert_eq!(load(folder).unwrap().key, first.key);
    }

    #[test]
    fn a_kept_file_with_another_secret_is_not_put_back() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        create(folder).unwrap();
        let other = fs::read(folder.join(FILE_NAME)).unwrap();
        let mut secret = create(folder).unwrap();
        let own = load(folder).unwrap();
        fs::write(folder.join(KEPT), [&sha256(b"")[..], &other].concat()).unwrap();
        fs::remove_file(folder.join(FILE_NAME)).unwrap();
        put_back(folder, &mut secret).unwrap();
        assert_eq!(load(folder).unwrap().key, own.key);
    }

    #[test]
    fn the_old_file_stays_until_a_later_start_of_the_computer() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let first = create(folder).unwrap();
        let forgotten = Forgotten::default();
        settle(folder, HOUR, forgotten.add()).unwrap();
        seal_again(folder, &[first.protection], system::seal, forgotten.add()).unwrap();
        wait_a_day(folder);
        // Only the browser was started again.
        settle(folder, 48 * HOUR, forgotten.add()).unwrap();
        assert!(folder.join(KEPT).exists() && forgotten.0.borrow().is_empty());
        settle(folder, HOUR, forgotten.add()).unwrap();
        assert!(!folder.join(KEPT).exists());
        // A copy of the old file still opens.
        assert!(forgotten.0.borrow().is_empty());
        assert_eq!(load(folder).unwrap().key, first.key);
    }

    #[test]
    fn a_key_that_is_still_needed_is_not_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let first = create(folder).unwrap();
        let forgotten = Forgotten::default();
        seal_again(folder, &[first.protection], seal_in_vain, forgotten.add()).unwrap();
        settle(folder, HOUR, forgotten.add()).unwrap();
        // The kept file is the same as the one in place now.
        wait_a_day(folder);
        settle(folder, HOUR, forgotten.add()).unwrap();
        assert!(!folder.join(KEPT).exists());
        assert_eq!(*forgotten.0.borrow(), [b"in vain"]);
        assert_eq!(load(folder).unwrap().key, first.key);
    }

    #[test]
    fn a_new_key_that_nothing_needs_is_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let first = create(folder).unwrap();
        let forgotten = Forgotten::default();
        {
            let _full = files::full_disk();
            let result = seal_again(folder, &[first.protection], seal_in_vain, forgotten.add());
            assert!(matches!(result, Err(Error::Io(_))));
        }
        let result = seal_again(
            folder,
            &[first.protection],
            |key| {
                create(folder)?;
                seal_in_vain(key)
            },
            forgotten.add(),
        );
        assert!(matches!(result, Err(Error::Refused(_))));
        assert_eq!(*forgotten.0.borrow(), [b"in vain", b"in vain"]);
    }

    /// Such as if the file of the person comes back from a slow drive, beside a new one.
    #[test]
    fn a_kept_file_of_another_secret_is_never_lost() {
        let changes: [fn(&Path, Protection) -> Result<()>; 2] = [
            |folder, _| settle(folder, HOUR, |_| {}),
            |folder, from| seal_again(folder, &[from], system::seal, |_| {}),
        ];
        for change in changes {
            let folder = tempfile::tempdir().unwrap();
            let folder = folder.path();
            create(folder).unwrap();
            let own = fs::read(folder.join(FILE_NAME)).unwrap();
            let new = create(folder).unwrap();
            remove_old(folder).unwrap();
            let own = [&sha256(b"")[..], &own].concat();
            fs::write(folder.join(KEPT), &own).unwrap();
            wait_a_day(folder);
            change(folder, new.protection).unwrap();
            assert_eq!(load(folder).unwrap().key, new.key);
            assert!(files::has_old(&folder.join(KEPT)).unwrap());
            let mut files = fs::read_dir(folder).unwrap();
            assert!(files.any(|file| fs::read(file.unwrap().path()).unwrap() == own));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_file_that_cannot_be_read_stays() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let secret = create(folder).unwrap();
        let kept = folder.join(KEPT);
        std::os::unix::fs::symlink(&kept, &kept).unwrap();
        assert!(matches!(files::read(&kept, 1), Err(Error::Io(_))));
        assert!(settle(folder, HOUR, |_| {}).is_err());
        assert!(seal_again(folder, &[secret.protection], system::seal, |_| {}).is_err());
        assert!(fs::symlink_metadata(&kept).is_ok());
        assert_eq!(load(folder).unwrap().key, secret.key);
    }

    #[test]
    fn a_file_that_comes_back_is_not_replaced() {
        for has_kept in [true, false] {
            let folder = tempfile::tempdir().unwrap();
            let folder = folder.path();
            let path = folder.join(FILE_NAME);
            let mut secret = create(folder).unwrap();
            if has_kept {
                seal_again(folder, &[secret.protection], seal_in_vain, |_| {}).unwrap();
            }
            fs::remove_file(&path).unwrap();
            let own = path.clone();
            files::once_read(&folder.join("device-secret.new"), move || {
                fs::write(own, "own").unwrap();
            });
            assert!(put_back(folder, &mut secret).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"own");
        }
    }

    #[test]
    fn a_kept_file_never_stands_in_for_another_secret() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let path = folder.join(FILE_NAME);
        let new = folder.join("new");
        let changes: [&dyn Fn(); 3] = [
            &|| {
                create(folder).unwrap();
            },
            &|| {
                create(&new).unwrap();
                put_in_place(&new, folder).unwrap();
            },
            // The person has copied another one here.
            &|| fs::write(&path, encode(Protection::Chip, b"another")).unwrap(),
        ];
        for (number, change) in changes.iter().enumerate() {
            let first = create(folder).unwrap();
            seal_again(folder, &[first.protection], seal_in_vain, |_| {}).unwrap();
            assert_eq!(load(folder).unwrap().key, first.key);
            change();
            if number < 2 {
                // It may still turn out to be of use, but only the person can bring it back.
                assert!(!folder.join(KEPT).exists());
                assert!(files::has_old(&folder.join(KEPT)).unwrap());
                fs::write(&path, encode(Protection::Chip, b"broken")).unwrap();
            }
            assert!(load(folder).is_err());
            let _ = settle(folder, HOUR, |_| {});
            assert!(load(folder).is_err());
            remove_old(folder).unwrap();
            assert!(!files::has_old(&folder.join(KEPT)).unwrap());
            assert!(!files::has_old(&path).unwrap());
        }
    }

    #[test]
    fn sealing_again_never_brings_back_an_old_secret() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let first = create(folder).unwrap();
        seal_again(folder, &[first.protection], system::seal, |_| {}).unwrap();
        assert_eq!(load(folder).unwrap().key, first.key);

        // While the chip is busy, the person restores a backup.
        let mut second = None;
        let result = seal_again(
            folder,
            &[first.protection],
            |key| {
                let new = folder.join("new");
                second = Some(create(&new)?.key);
                put_in_place(&new, folder)?;
                system::seal(key)
            },
            |_| {},
        );
        assert!(matches!(result, Err(Error::Refused(_))));
        assert_eq!(load(folder).unwrap().key, second.unwrap());
    }

    #[test]
    fn a_lost_secret_is_not_a_first_start() {
        let folder = tempfile::tempdir().unwrap();
        for folder in [folder.path(), &folder.path().join("gone")] {
            let result = load(folder);
            assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
            assert!(!folder.join(FILE_NAME).exists());
        }
    }

    #[test]
    fn damage_never_leads_to_a_new_secret() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(FILE_NAME);
        create(folder.path()).unwrap();
        let good = fs::read(&path).unwrap();

        let mut bad: Vec<Vec<u8>> = (0..good.len()).map(|end| good[..end].to_vec()).collect();
        bad.push([&good[..], b"x"].concat());
        bad.push(vec![0; LARGEST_FILE as usize + 1]);
        for place in 0..good.len() {
            let mut changed = good.clone();
            changed[place] ^= 1;
            bad.push(changed);
        }
        for bad in bad {
            fs::write(&path, &bad).unwrap();
            assert!(matches!(
                load(folder.path()),
                Err(Error::Damaged(_) | Error::Unsupported(_))
            ));
            assert!(fs::read(&path).unwrap() == bad, "the file was replaced");
        }
        fs::write(&path, &good).unwrap();
        load(folder.path()).unwrap();
    }

    #[test]
    fn each_kind_of_protection_stays_the_same() {
        for (number, kind) in [
            (1, Protection::ChipAlone),
            (2, Protection::Account),
            (3, Protection::FileOnly),
            (4, Protection::Chip),
        ] {
            let data = encode(kind, b"x");
            assert_eq!(data[9], number);
            assert_eq!(decode(&data).unwrap(), (kind, &b"x"[..]));
        }
    }

    #[test]
    fn accepts_only_what_it_knows() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(FILE_NAME);
        let load_changed = |change: fn(&mut Vec<u8>)| {
            let mut data = encode(Protection::FileOnly, &[7; KEY_SIZE]);
            let end = data.len() - CHECKSUM_SIZE;
            data.truncate(end);
            change(&mut data);
            let checksum = sha256(&data);
            data.extend_from_slice(&checksum);
            files::replace(&path, &data).unwrap();
            load(folder.path())
        };
        // The version comes after the magic, and then the kind of protection.
        assert_eq!(MAGIC.len(), 8);
        assert!(matches!(
            load_changed(|data| data[8] = VERSION + 1),
            Err(Error::Unsupported(_))
        ));
        let changes: [fn(&mut Vec<u8>); 4] = [
            |data| data[8] = 0,
            |data| data[9] = 0,
            |data| data[9] = 5,
            |data| data.truncate(9),
        ];
        for change in changes {
            assert!(matches!(load_changed(change), Err(Error::Damaged(_))));
        }
        // Files of an older vault still open.
        assert_eq!(load_changed(|data| data[8] = 1).is_ok(), cfg!(not(windows)));
        // From another computer, or the wrong size.
        assert!(load_changed(|data| data[9] = Protection::ChipAlone as u8).is_err());
        assert!(load_changed(|data| data[9] = Protection::Chip as u8).is_err());
        assert!(load_changed(|data| data[9] = Protection::Account as u8).is_err());
        assert!(load_changed(|data| data.push(0)).is_err());
        assert!(load_changed(|data| data.truncate(10)).is_err());
        assert_eq!(load_changed(|_| {}).is_ok(), cfg!(not(windows)));
    }

    #[cfg(unix)]
    #[test]
    fn only_the_person_can_open_the_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(FILE_NAME);
        let first = create(folder.path()).unwrap();
        let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600);
        for wrong in [0o644, 0o666, 0o640] {
            fs::set_permissions(&path, PermissionsExt::from_mode(wrong)).unwrap();
            assert_eq!(load(folder.path()).unwrap().key, first.key);
            assert_eq!(mode(), 0o600);
        }

        let elsewhere = folder.path().join("elsewhere");
        fs::rename(&path, &elsewhere).unwrap();
        // Something else is wrong, and that says nothing about the file.
        assert!(fits(&elsewhere, &first));
        symlink(&elsewhere, &path).unwrap();
        assert!(load(folder.path()).is_err());
    }

    #[test]
    fn nothing_is_printed() {
        let secret = DeviceSecret {
            key: Key::random(),
            protection: Protection::FileOnly,
        };
        assert_eq!(
            format!("{secret:?}"),
            "DeviceSecret { key: Key(..), protection: FileOnly }"
        );
    }

    proptest! {
        #[test]
        fn hostile_files_are_only_errors(data in prop::collection::vec(any::<u8>(), 0..200)) {
            prop_assert!(decode(&data).is_err());
            let started = [&MAGIC[..], &[VERSION], &data].concat();
            prop_assert!(decode(&started).is_err());
        }
    }
}
