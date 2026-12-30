//! The device secret: random bytes that stay on this computer. The vault file can't be opened
//! without them, so a copy of that file alone is worth nothing, even with the master password.
//!
//! The file holds a magic, a version, how the secret is protected, the protected secret, and a
//! checksum of all that. The checksum is there to tell damage from a wrong computer. It doesn't
//! stop anyone from changing the file, but a changed secret only makes the vault stay closed.

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use zeroize::Zeroizing;

use crate::crypto::sha256;
use crate::secret::Key;
use crate::{Error, Result, files};

#[cfg_attr(windows, path = "device/windows.rs")]
#[cfg_attr(not(windows), path = "device/file_only.rs")]
mod system;

/// In the folder of the vault.
pub const FILE_NAME: &str = "device-secret";
const MAGIC: &[u8; 8] = b"RB-DEVIC";
/// Version 1 had no [`Protection::Chip`].
const VERSION: u8 = 2;
const CHECKSUM_SIZE: usize = 32;
/// Far more than any kind of protection needs.
const LARGEST_FILE: u64 = 16 * 1024;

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

/// Reads the device secret, or makes one if there is none and `vault_exists` is false.
///
/// Anything else is an error, and never leads to a new secret, as the old one may still turn up:
/// - [`Error::NotFound`]: there is a vault, but its secret is gone.
/// - [`Error::Damaged`]: the file was changed or cut off.
/// - [`Error::WrongKey`]: the file is fine, but comes from another computer or account.
/// - Others may be temporary, such as a security chip that isn't ready.
///
/// The recovery code opens the vault in all these cases. Then it needs a new secret: [`create`].
/// Two vaults must not do this at the same time, so lock the folder first.
pub fn load_or_create(folder: &Path, vault_exists: bool) -> Result<DeviceSecret> {
    match load(folder) {
        Err(Error::NotFound) if !vault_exists => create(folder),
        result => result,
    }
}

/// Makes a new device secret, in place of any old one, which is set aside: it may only have failed
/// for now, and nothing else opens the vault that used it. The caller must be about to make a new
/// vault from the contents of that one.
///
/// A security chip can take many seconds for this.
pub fn create(folder: &Path) -> Result<DeviceSecret> {
    files::make_private_folder(folder)?;
    let key = Key::random();
    let (protection, sealed) = system::seal(&key)?;
    let path = folder.join(FILE_NAME);
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    files::set_aside(&path)?;
    files::replace_checked(&path, &encode(protection, &sealed), |written| {
        // Before anything depends on it.
        let (protection, sealed) = decode(written)?;
        if system::unseal(protection, sealed)? != key {
            return Err(Error::Damaged("the new device secret"));
        }
        Ok(())
    })?;
    Ok(DeviceSecret { key, protection })
}

/// Moves the secret that [`create`] made in the folder `new` to `folder`. The one that was there is
/// set aside.
pub fn put_in_place(new: &Path, folder: &Path) -> Result<()> {
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    files::put_in_place(&new.join(FILE_NAME), &folder.join(FILE_NAME))
}

/// Seals the same secret with the security chip and the account, if that didn't work when it was
/// made, or if an older vault made it. Can take many seconds, so call it on a thread of its own,
/// while the folder is locked.
pub fn upgrade(folder: &Path) -> Result<()> {
    #[cfg(windows)]
    seal_again(
        folder,
        &[Protection::Account, Protection::ChipAlone],
        system::seal_with_chip,
    )?;
    #[cfg(not(windows))]
    let _ = folder;
    Ok(())
}

// Built everywhere, so that CodeQL reads it, which runs on Linux and without the tests.
#[cfg_attr(not(windows), allow(dead_code))]
fn seal_again(
    folder: &Path,
    from: &[Protection],
    seal: impl FnOnce(&Key) -> Result<(Protection, Zeroizing<Vec<u8>>)>,
) -> Result<()> {
    let path = folder.join(FILE_NAME);
    let before = files::read(&path, LARGEST_FILE)?;
    let (protection, sealed) = decode(&before)?;
    if !from.contains(&protection) {
        return Ok(());
    }
    // Not under the lock, because nobody should have to wait for a slow chip.
    let (protection, sealed) = seal(&system::unseal(protection, sealed)?)?;
    let _alone = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
    // The person may have restored a backup in the meantime, with a new secret.
    if files::read(&path, LARGEST_FILE)? != before {
        return Err(Error::Refused("the device secret has changed"));
    }
    files::replace(&path, &encode(protection, &sealed))
}

fn load(folder: &Path) -> Result<DeviceSecret> {
    let path = folder.join(FILE_NAME);
    #[cfg(unix)]
    make_private(&path)?;
    let data = files::read(&path, LARGEST_FILE)?;
    let (protection, sealed) = decode(&data)?;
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
    use std::fs;

    use proptest::prelude::*;

    use super::*;
    use crate::secret::KEY_SIZE;

    #[test]
    fn stays_the_same() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().join("new");
        let first = load_or_create(&folder, false).unwrap();
        for vault_exists in [false, true] {
            let again = load_or_create(&folder, vault_exists).unwrap();
            assert_eq!(again.key, first.key);
            assert_eq!(again.protection, first.protection);
        }
        assert_eq!(first.protection == Protection::FileOnly, cfg!(not(windows)));

        // Only when asked to, and the old one stays.
        let old = fs::read(folder.join(FILE_NAME)).unwrap();
        assert_ne!(create(&folder).unwrap().key, first.key);
        let mut files = fs::read_dir(&folder).unwrap();
        assert!(files.any(|file| fs::read(file.unwrap().path()).unwrap() == old));
    }

    #[test]
    fn sealing_again_never_brings_back_an_old_secret() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let first = create(folder).unwrap();
        seal_again(folder, &[first.protection], system::seal).unwrap();
        assert_eq!(load(folder).unwrap().key, first.key);

        // While the chip is busy, the person restores a backup.
        let mut second = None;
        let result = seal_again(folder, &[first.protection], |key| {
            let new = folder.join("new");
            second = Some(create(&new)?.key);
            put_in_place(&new, folder)?;
            system::seal(key)
        });
        assert!(matches!(result, Err(Error::Refused(_))));
        assert_eq!(load(folder).unwrap().key, second.unwrap());
    }

    #[test]
    fn a_lost_secret_is_not_a_first_start() {
        let folder = tempfile::tempdir().unwrap();
        for folder in [folder.path(), &folder.path().join("gone")] {
            let result = load_or_create(folder, true);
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
            for vault_exists in [false, true] {
                assert!(matches!(
                    load_or_create(folder.path(), vault_exists),
                    Err(Error::Damaged(_) | Error::Unsupported(_))
                ));
            }
            assert!(fs::read(&path).unwrap() == bad, "the file was replaced");
        }
        fs::write(&path, &good).unwrap();
        load_or_create(folder.path(), true).unwrap();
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
            assert_eq!(load_or_create(folder.path(), true).unwrap().key, first.key);
            assert_eq!(mode(), 0o600);
        }

        let elsewhere = folder.path().join("elsewhere");
        fs::rename(&path, &elsewhere).unwrap();
        symlink(&elsewhere, &path).unwrap();
        assert!(load_or_create(folder.path(), true).is_err());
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
