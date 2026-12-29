//! Making a vault, changing its password, and getting back in with the recovery code. Only the
//! vault's own window will do these things. The browser can't ask for them.

use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::backup::Backup;
use crate::crypto::{self, PasswordCost};
use crate::device::{self, DeviceSecret};
use crate::model::Contents;
use crate::recovery::RecoveryCode;
use crate::secret::{Key, SecretString};
use crate::sign_ins::SignIns;
use crate::store::{self, Keys, Store};
use crate::{Error, Result, backup, files};

/// How long the master password should take, for the person and for someone who guesses.
const TIME_FOR_PASSWORD: Duration = Duration::from_millis(500);
/// How long to wait for another vault program to end. After the browser crashed, the old one may
/// need a moment to notice.
const WAIT_FOR_OTHERS: Duration = Duration::from_secs(6);

/// Where a restored vault is made. A crash can leave this folder behind.
const RESTORED: &str = "restored";

/// Where everything is.
#[derive(Clone, Debug)]
pub struct Places {
    /// The vault, the saved sign-ins and the device secret.
    pub folder: PathBuf,
    pub backups: PathBuf,
}

impl Places {
    /// The person's own ones on this computer.
    pub fn standard() -> Result<Self> {
        let backups = backup::default_folder()?;
        let folder = backups.with_file_name("Vault");
        files::make_private_folder(&folder)?;
        Ok(Self { folder, backups })
    }

    pub fn vault(&self) -> PathBuf {
        self.folder.join("vault")
    }

    pub fn sign_ins(&self) -> PathBuf {
        self.folder.join("sign-ins")
    }

    pub fn has_vault(&self) -> bool {
        // If it's unclear, there is one: a new one must never take its place.
        fs::symlink_metadata(self.vault()).map_or_else(
            |error| error.kind() != std::io::ErrorKind::NotFound,
            |_| true,
        )
    }

    /// Keeps other vault programs away until the file is dropped. Two at once could undo each
    /// other's changes. Waits a few seconds if there is one.
    pub fn lock(&self) -> Result<File> {
        self.lock_within(WAIT_FOR_OTHERS)
    }

    fn lock_within(&self, limit: Duration) -> Result<File> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.folder.join("in-use"))?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) if start.elapsed() < limit => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(Error::Refused("the vault is already in use"));
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
    }
}

/// At least the minimum, and more on a fast computer.
pub fn cost_for_this_computer() -> Result<PasswordCost> {
    let mut cost = PasswordCost::MINIMUM;
    let start = Instant::now();
    crypto::password_key(&"a password".into(), &[0; 16], cost)?;
    let one_pass = start.elapsed().as_millis().max(1) / u128::from(cost.passes);
    let passes = TIME_FOR_PASSWORD.as_millis() / one_pass.max(1);
    // The limit keeps a wrong measurement from making the vault unusable.
    cost.passes = u32::try_from(passes)
        .unwrap_or(u32::MAX)
        .clamp(cost.passes, 24);
    Ok(cost)
}

/// A change was made, but some of what belongs to it may have failed: replacing the backups and the
/// sign-ins, or removing old copies of the vault. Then those can still be opened with the old
/// password or code, so tell the person. The next unlock tries again.
#[derive(Debug)]
#[must_use]
pub struct Unfinished(pub Option<Error>);

/// Makes a vault. `code` comes from [`RecoveryCode::generate`], and the person must have written it
/// down and confirmed it before this.
///
/// Refused if there are backups, as the person may have lost a vault and need [`restore`] instead.
/// With `although_backups_exist` it goes on, and leaves them alone.
pub fn create(
    places: &Places,
    password: &SecretString,
    device: &DeviceSecret,
    cost: PasswordCost,
    code: &RecoveryCode,
    although_backups_exist: bool,
) -> Result<()> {
    if !although_backups_exist && !backup::list(&places.backups)?.is_empty() {
        return Err(Error::Refused("there are backups of a vault"));
    }
    store::create(
        &places.vault(),
        password,
        &device.key,
        cost,
        &code.backup_key(),
        &Contents::default(),
    )?;
    Ok(())
}

/// Changes the master password. An error means that the old one is still right.
///
/// If the old one may have leaked, pass a new recovery code that the person has written down and
/// confirmed. Then the old password, the old code, and copies of the old file are of no use for
/// anything that is saved from now on, and everything here that they open is removed.
///
/// That includes what is left from before a vault was restored. So with a new code this is refused
/// until [`confirm_restore`], unless `nothing_is_missing` says that the person is sure.
pub fn change_password(
    places: &Places,
    old: &SecretString,
    new: &SecretString,
    device: &DeviceSecret,
    cost: PasswordCost,
    new_code: Option<&RecoveryCode>,
    nothing_is_missing: bool,
) -> Result<(Keys, Unfinished)> {
    let path = places.vault();
    let Some(new_code) = new_code else {
        let keys = store::change_password(&path, old, new, &device.key, cost, None)?;
        return Ok((keys, Unfinished(None)));
    };
    let old_keys = store::unlock(&path, old, &device.key)?;
    if !nothing_is_missing {
        let store = Store::load(&path, &old_keys.items)?;
        let has_old_vaults = !store.old_vaults_must_go()
            && (files::has_old(&path)? || files::has_old(&places.folder.join(device::FILE_NAME))?);
        if has_old_vaults || !store.kept_backups().is_empty() {
            return Err(Error::Refused(backup::NOT_CONFIRMED));
        }
    }
    // Broken sign-ins are no reason to keep a password that may have leaked.
    let sign_ins = open_sign_ins(places, &old_keys.sign_ins, &device.key);
    let backup_key = new_code.backup_key();
    let keys = store::change_password(&path, old, new, &device.key, cost, Some(&backup_key))?;

    // Each of these happens even if another one fails.
    let results = [
        sign_ins
            .and_then(|mut all| all.change_key(&old_keys.sign_ins, &keys.sign_ins))
            .or_else(|_| remove(&places.sign_ins())),
        Store::load(&path, &keys.items)
            .and_then(|mut store| check_backups(places, &mut store, &keys.items)),
    ];
    let problem = results.into_iter().find_map(Result::err);
    Ok((keys, Unfinished(problem)))
}

/// Changes the recovery code to one that the person has written down and confirmed. The vault comes
/// first, and then a new backup takes the place of all that the old code opens. An error means that
/// the old code is still right.
///
/// The old code also opens the backups from before a vault was restored. So this is refused until
/// [`confirm_restore`], unless `nothing_is_missing` says that the person is sure.
pub fn change_code(
    places: &Places,
    store: &mut Store,
    items_key: &Key,
    code: &RecoveryCode,
    nothing_is_missing: bool,
) -> Result<Unfinished> {
    if !nothing_is_missing && !store.kept_backups().is_empty() {
        return Err(Error::Refused(backup::NOT_CONFIRMED));
    }
    store.set_backup_key(&code.backup_key(), items_key)?;
    Ok(Unfinished(check_backups(places, store, items_key).err()))
}

/// Finishes what a crash may have interrupted. Call this after each unlock. It makes sure that the
/// newest backup has everything and fits the recovery code, that no backup is left that an earlier
/// code opens, and that old vaults are gone if they have to be.
pub fn check_backups(places: &Places, store: &mut Store, items_key: &Key) -> Result<()> {
    if store.is_partial() {
        return Err(Error::Refused("a damaged vault can't be backed up"));
    }
    let backups = check_newest(places, store, items_key);
    if store.old_vaults_must_go() {
        remove_old_vaults(places)?;
        store.old_vaults_are_gone(items_key)?;
    }
    backups
}

fn check_newest(places: &Places, store: &Store, items_key: &Key) -> Result<()> {
    let key = store.backup_key(items_key)?;
    let contents = store.contents(items_key)?;
    if !backup::is_current(&places.backups, &key, &contents.items)? {
        backup::write(&places.backups, &key, &contents)?;
    }
    let replaced = store.replaced_backup_keys(items_key)?;
    backup::remove_made_with(&places.backups, &replaced, &contents.kept_backups)
}

/// Removes the vaults and device secrets that [`restore`] set aside, and lets old backups go as
/// usual. Only do this once the person has looked and is sure that nothing is missing.
pub fn confirm_restore(places: &Places, store: &mut Store, items_key: &Key) -> Result<Unfinished> {
    store.confirm_restore(items_key)?;
    Ok(Unfinished(check_backups(places, store, items_key).err()))
}

fn remove_old_vaults(places: &Places) -> Result<()> {
    let results = [
        files::remove_old(&places.vault()),
        files::remove_old(&places.folder.join(device::FILE_NAME)),
        remove_folder(&places.folder.join(RESTORED)),
    ];
    results.into_iter().collect()
}

/// Opens the saved sign-ins. If they don't belong to this vault any more or are damaged, it
/// starts again without any, because all that is lost is having to sign in again.
pub fn open_sign_ins(places: &Places, key: &Key, device: &Key) -> Result<SignIns> {
    let path = places.sign_ins();
    match SignIns::open(&path, key, device) {
        Err(Error::WrongKey | Error::Damaged(_)) => {
            remove(&path)?;
            SignIns::open(&path, key, device)
        }
        result => result,
    }
}

/// What [`restore`] did.
#[derive(Debug)]
pub struct Restored {
    pub device: DeviceSecret,
    /// Backups with other items that this code opens too, and that are newer than the one that was
    /// restored. Show them to the person, who may have wanted one of these.
    pub newer_backups: Vec<Backup>,
}

/// Makes a new vault from a backup, for when the master password is forgotten, the vault is
/// damaged, or the security chip was replaced.
///
/// The backup may be older than what was here. So the old vault stays beside the new one under
/// another name, and the newest backup from before stays as well, until [`confirm_restore`].
///
/// If there is a problem with the device secret, the vault needs a new one, and the old file can't
/// be opened any more unless the old secret works again. So this is refused unless
/// `may_replace_device` says that the person agreed. The old secret stays too, under another name.
pub fn restore(
    places: &Places,
    backup: &Path,
    code: &RecoveryCode,
    password: &SecretString,
    cost: PasswordCost,
    may_replace_device: bool,
) -> Result<Restored> {
    let mut contents = backup::open(backup, code)?;
    let newer_backups = remember_others(places, backup, code, &mut contents)?;
    // Everything is finished in a folder of its own before anything here changes.
    let new = places.folder.join(RESTORED);
    remove_folder(&new)?;
    files::make_private_folder(&new)?;
    let result = restore_in(
        places,
        &new,
        &contents,
        code,
        password,
        cost,
        may_replace_device,
    );
    // Nobody needs it any more, and the next restore tries again.
    let _ = remove_folder(&new);
    Ok(Restored {
        device: result?,
        newer_backups,
    })
}

/// Adds what the vault has to know about the other backups to the contents of the one at `chosen`.
/// Returns those that are newer.
fn remember_others(
    places: &Places,
    chosen: &Path,
    code: &RecoveryCode,
    contents: &mut Contents,
) -> Result<Vec<Backup>> {
    let key = code.backup_key();
    let backups = backup::list(&places.backups)?;
    let names: Vec<_> = backups.iter().map(Backup::name).collect();
    let mut newer = Vec::new();
    let mut is_newest = true;
    for backup in backups {
        match backup::open_with_key(&backup.path, &key) {
            Ok(mut other) => {
                if is_newest {
                    is_newest = false;
                    contents.kept_backups.push(backup.name());
                    // Of an earlier restore that the person hasn't confirmed yet.
                    contents.kept_backups.append(&mut other.kept_backups);
                    (contents.replaced_backup_keys).append(&mut other.replaced_backup_keys);
                }
                if backup.is_newer_than(chosen, contents.made) && other.items != contents.items {
                    newer.push(backup);
                }
            }
            // It may be the newest one, and readable again later.
            Err(Error::Io(_)) => contents.kept_backups.push(backup.name()),
            Err(_) => {}
        }
    }
    let kept = &mut contents.kept_backups;
    kept.retain(|name| names.contains(name));
    kept.sort();
    kept.dedup();
    let mut replaced = Vec::new();
    for old in contents.replaced_backup_keys.drain(..) {
        if old.reveal() != key.bytes() && !replaced.contains(&old) {
            replaced.push(old);
        }
    }
    contents.replaced_backup_keys = replaced;
    Ok(newer)
}

fn restore_in(
    places: &Places,
    new: &Path,
    contents: &Contents,
    code: &RecoveryCode,
    password: &SecretString,
    cost: PasswordCost,
    may_replace_device: bool,
) -> Result<DeviceSecret> {
    let (device, is_new) = match device::load_or_create(&places.folder, true) {
        Ok(device) => (device, false),
        // Another computer, where nothing can be lost.
        Err(Error::NotFound) if !places.has_vault() => (device::create(new)?, true),
        Err(_) if may_replace_device => (device::create(new)?, true),
        Err(_) => {
            return Err(Error::Refused(
                "the device secret doesn't work, and the person hasn't agreed to a new one",
            ));
        }
    };
    let vault = new.join("vault");
    let backup_key = code.backup_key();
    store::create(&vault, password, &device.key, cost, &backup_key, contents)?;

    // A crash between these two leaves the old vault with a new secret. Then the recovery code
    // is needed once more, but nothing is lost.
    if is_new {
        device::put_in_place(new, &places.folder)?;
    }
    files::put_in_place(&vault, &places.vault())?;
    Ok(device)
}

fn remove_folder(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path).map_err(Error::from) {
        Err(Error::NotFound) => Ok(()),
        result => result,
    }
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path).map_err(Error::from) {
        Err(Error::NotFound) => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::model::{Entry, Item, Login};

    const COST: PasswordCost = PasswordCost::FOR_TESTS;

    fn places() -> (TempDir, Places) {
        let folder = tempfile::tempdir().unwrap();
        let places = Places {
            folder: folder.path().join("vault"),
            backups: folder.path().join("backups"),
        };
        files::make_private_folder(&places.folder).unwrap();
        (folder, places)
    }

    fn login(name: &str) -> Item {
        Item::Login(Login {
            name: name.into(),
            ..Login::default()
        })
    }

    /// A vault with the password "old", one login and one backup.
    struct Setup {
        _folder: TempDir,
        places: Places,
        device: DeviceSecret,
        code: RecoveryCode,
        backup: PathBuf,
        contents: Contents,
    }

    fn setup() -> Setup {
        let (_folder, places) = places();
        let device = device::load_or_create(&places.folder, false).unwrap();
        let code = RecoveryCode::generate();
        create(&places, &"old".into(), &device, COST, &code, false).unwrap();
        let (mut store, keys) = open(&places, "old", &device);
        let item = Entry {
            changed: 5,
            ..Entry::new(login("bank"))
        };
        store.add_all(&[item], &keys.items).unwrap();
        let contents = store.contents(&keys.items).unwrap();
        let backup = backup::write(&places.backups, &code.backup_key(), &contents).unwrap();
        Setup {
            _folder,
            places,
            device,
            code,
            backup,
            contents,
        }
    }

    fn open(places: &Places, password: &str, device: &DeviceSecret) -> (Store, Keys) {
        let keys = store::unlock(&places.vault(), &password.into(), &device.key).unwrap();
        (Store::load(&places.vault(), &keys.items).unwrap(), keys)
    }

    impl Setup {
        fn restore(&self, may_replace_device: bool) -> Result<DeviceSecret> {
            let (code, new) = (&self.code, "new".into());
            restore(
                &self.places,
                &self.backup,
                code,
                &new,
                COST,
                may_replace_device,
            )
            .map(|restored| restored.device)
        }

        /// Saves another login, with a backup.
        fn save(&self, name: &str, password: &str) -> PathBuf {
            let (mut store, keys) = open(&self.places, password, &self.device);
            store.put(None, &login(name), &keys.items).unwrap();
            let contents = store.contents(&keys.items).unwrap();
            backup::write(&self.places.backups, &self.code.backup_key(), &contents).unwrap()
        }

        /// The contents of all files that were set aside.
        fn old_files(&self) -> Vec<Vec<u8>> {
            let entries = fs::read_dir(&self.places.folder).unwrap();
            let paths = entries.map(|entry| entry.unwrap().path());
            paths
                .filter(|path| path.to_str().unwrap().contains(".old-"))
                .map(|path| fs::read(path).unwrap_or_default())
                .collect()
        }

        fn codes_that_open_backups(&self, codes: &[&RecoveryCode]) -> Vec<usize> {
            let backups = backup::list(&self.places.backups).unwrap();
            let fitting = backups.iter().map(|backup| {
                (codes.iter())
                    .position(|code| backup::open(&backup.path, code).is_ok())
                    .unwrap()
            });
            fitting.collect()
        }
    }

    #[test]
    fn the_recovery_code_brings_everything_back() {
        for lost in ["password", device::FILE_NAME, "vault"] {
            let setup = setup();
            let places = &setup.places;
            if lost != "password" {
                fs::write(places.folder.join(lost), "broken").unwrap();
            }
            let old = fs::read(places.vault()).unwrap();

            let wrong = RecoveryCode::generate();
            assert!(restore(places, &setup.backup, &wrong, &"new".into(), COST, true).is_err());
            assert_eq!(setup.old_files().len(), 0);
            let device = setup.restore(lost == device::FILE_NAME).unwrap();
            let (store, keys) = open(places, "new", &device);
            // With the same ids and times.
            let contents = store.contents(&keys.items).unwrap();
            assert_eq!(contents.items, setup.contents.items);
            // The same code keeps working for new backups.
            assert_eq!(
                store.backup_key(&keys.items).unwrap(),
                setup.code.backup_key()
            );
            assert!(setup.old_files().contains(&old));
            assert!(!places.folder.join(RESTORED).exists());
        }
    }

    #[test]
    fn restoring_never_overwrites_anything() {
        let setup = setup();
        let path = setup.places.vault();
        let mut before = vec![fs::read(&path).unwrap()];
        setup.restore(false).unwrap();
        before.push(fs::read(&path).unwrap());
        setup.restore(false).unwrap();
        let old = setup.old_files();
        assert!(old.len() == 2 && before.iter().all(|file| old.contains(file)));

        let left_over = setup.places.folder.join(RESTORED);
        fs::create_dir(&left_over).unwrap();
        remove_old_vaults(&setup.places).unwrap();
        assert!(setup.old_files().is_empty() && !left_over.exists());
        open(&setup.places, "new", &setup.device);
    }

    #[test]
    fn restores_when_the_vault_cannot_be_read() {
        let setup = setup();
        // Even an administrator can't read this as a file, or give it a second name.
        fs::remove_file(setup.places.vault()).unwrap();
        fs::create_dir(setup.places.vault()).unwrap();
        let device = setup.restore(false).unwrap();
        open(&setup.places, "new", &device);
        assert_eq!(setup.old_files().len(), 1);
    }

    #[test]
    fn a_new_device_secret_needs_a_yes_and_keeps_the_old_one() {
        // Damaged, of a newer version, of another computer, and unreadable.
        let mut foreign = b"RB-DEVIC\x01\x01".to_vec();
        foreign.extend_from_slice(&crypto::sha256(&foreign));
        for bad in [&b"broken"[..], b"RB-DEVIC\x09", &foreign, b""] {
            let setup = setup();
            let path = setup.places.folder.join(device::FILE_NAME);
            let vault = fs::read(setup.places.vault()).unwrap();
            fs::write(&path, bad).unwrap();
            assert!(matches!(setup.restore(false), Err(Error::Refused(_))));
            assert_eq!(fs::read(&path).unwrap(), bad);
            assert_eq!(fs::read(setup.places.vault()).unwrap(), vault);
            assert_eq!(setup.old_files().len(), 0);

            let device = setup.restore(true).unwrap();
            assert!(device.key != setup.device.key);
            let loaded = device::load_or_create(&setup.places.folder, true).unwrap();
            open(&setup.places, "new", &loaded);
            let old = setup.old_files();
            assert!(old.len() == 2 && old.contains(&bad.to_vec()) && old.contains(&vault));
        }
    }

    #[test]
    fn restores_on_another_computer() {
        let setup = setup();
        let (_folder, places) = places();
        let (backup, code) = (&setup.backup, &setup.code);
        let device = restore(&places, backup, code, &"new".into(), COST, false).unwrap();
        let (store, _) = open(&places, "new", &device.device);
        assert_eq!(store.list().len(), 1);
    }

    #[test]
    fn a_new_vault_never_pushes_out_backups() {
        let setup = setup();
        let places = &setup.places;
        fs::remove_file(places.vault()).unwrap();
        let code = RecoveryCode::generate();
        let create = |anyway| create(places, &"x".into(), &setup.device, COST, &code, anyway);
        assert!(matches!(create(false), Err(Error::Refused(_))));
        assert!(!places.has_vault());
        create(true).unwrap();
        let (store, keys) = open(places, "x", &setup.device);
        let contents = store.contents(&keys.items).unwrap();
        for _ in 0..10 {
            backup::write(&places.backups, &code.backup_key(), &contents).unwrap();
        }
        assert!(backup::open(&setup.backup, &setup.code).is_ok());
    }

    #[test]
    fn nothing_that_leaked_opens_anything_later() {
        let setup = setup();
        let places = &setup.places;
        setup.restore(false).unwrap();
        assert_eq!(setup.old_files().len(), 1);
        let new_code = RecoveryCode::generate();
        let [old, new] = ["new", "newer"].map(SecretString::from);
        let device = &setup.device;
        // The code that is in use may have leaked too.
        let same = change_password(places, &old, &new, device, COST, Some(&setup.code), true);
        assert!(matches!(same, Err(Error::Refused(_))));
        open(places, "new", device);

        let (keys, unfinished) =
            change_password(places, &old, &new, device, COST, Some(&new_code), true).unwrap();
        assert!(unfinished.0.is_none());
        let (store, _) = open(places, "newer", device);
        assert_eq!(
            store.backup_key(&keys.items).unwrap(),
            new_code.backup_key()
        );
        assert_eq!(setup.old_files().len(), 0);
        assert_eq!(
            setup.codes_that_open_backups(&[&setup.code, &new_code]),
            [1]
        );
        let backup = backup::list(&places.backups).unwrap().remove(0);
        let contents = backup::open(&backup.path, &new_code).unwrap();
        assert_eq!(contents.items, setup.contents.items);
    }

    #[test]
    fn a_new_code_replaces_the_backups() {
        let setup = setup();
        let places = &setup.places;
        // Not made by this vault.
        let other = RecoveryCode::generate();
        backup::write(&places.backups, &other.backup_key(), &setup.contents).unwrap();
        let new = RecoveryCode::generate();
        let codes = [&setup.code, &new, &other];
        let (mut store, keys) = open(places, "old", &setup.device);
        let unfinished = change_code(places, &mut store, &keys.items, &new, false).unwrap();
        assert!(unfinished.0.is_none());
        assert_eq!(setup.codes_that_open_backups(&codes), [1, 2]);
        assert!(change_code(places, &mut store, &keys.items, &setup.code, false).is_err());
        assert_eq!(setup.codes_that_open_backups(&codes), [1, 2]);
    }

    #[test]
    fn a_crash_between_the_vault_and_the_backups_is_repaired() {
        let setup = setup();
        let places = &setup.places;
        let new = RecoveryCode::generate();
        let codes = [&setup.code, &new];
        let (mut store, keys) = open(places, "old", &setup.device);
        let key = &keys.items;
        store.set_backup_key(&new.backup_key(), key).unwrap();
        assert_eq!(setup.codes_that_open_backups(&codes), [0]);

        // Twice, because there may be a crash before the old ones are removed.
        for _ in 0..2 {
            check_backups(places, &mut store, key).unwrap();
            assert!(!setup.codes_that_open_backups(&codes).contains(&0));
            backup::write(&places.backups, &setup.code.backup_key(), &setup.contents).unwrap();
            backup::write(&places.backups, &new.backup_key(), &setup.contents).unwrap();
        }
        check_backups(places, &mut store, key).unwrap();
        assert!(!setup.codes_that_open_backups(&codes).contains(&0));

        // Neither damaged nor outdated ones count, and a missing folder is no problem.
        let newest = backup::list(&places.backups).unwrap().remove(0).path;
        store.put(None, &login("later"), key).unwrap();
        check_backups(places, &mut store, key).unwrap();
        let again = backup::list(&places.backups).unwrap();
        assert!(again[0].path != newest);
        assert_eq!(backup::open(&again[0].path, &new).unwrap().items.len(), 2);
        // Nothing to do.
        check_backups(places, &mut store, key).unwrap();
        assert_eq!(backup::list(&places.backups).unwrap(), again);
        let newest = backup::list(&places.backups).unwrap().remove(0).path;
        fs::write(&newest, "").unwrap();
        check_backups(places, &mut store, key).unwrap();
        let again = backup::list(&places.backups).unwrap().remove(0).path;
        assert!(again != newest && backup::open(&again, &new).is_ok());
        fs::remove_dir_all(&places.backups).unwrap();
        check_backups(places, &mut store, key).unwrap();
        assert_eq!(setup.codes_that_open_backups(&codes), [1]);
    }

    #[test]
    fn a_changed_password_is_never_an_error() {
        let setup = setup();
        let places = &setup.places;
        // Something that can't be removed is in the way.
        fs::create_dir(places.sign_ins()).unwrap();
        fs::write(places.sign_ins().join("file"), "").unwrap();
        let [old, new] = ["old", "new"].map(SecretString::from);
        let code = RecoveryCode::generate();
        let (_, unfinished) =
            change_password(places, &old, &new, &setup.device, COST, Some(&code), false).unwrap();
        assert!(unfinished.0.is_some());
        open(places, "new", &setup.device);
        // The other steps still happened.
        assert_eq!(setup.codes_that_open_backups(&[&setup.code, &code]), [1]);
    }

    #[test]
    fn restoring_an_older_backup_loses_nothing() {
        let setup = setup();
        let places = &setup.places;
        // As the one that is restored needn't stay, its contents being here.
        let older = places.folder.join(setup.backup.file_name().unwrap());
        fs::copy(&setup.backup, &older).unwrap();
        let newer = setup.save("two", "old");
        let restore = || {
            let new = "new".into();
            restore(places, &older, &setup.code, &new, COST, false).unwrap()
        };
        let paths = |restored: Restored| -> Vec<PathBuf> {
            let backups = restored.newer_backups.into_iter();
            backups.map(|backup| backup.path).collect()
        };
        assert!(paths(restore()).iter().eq([&newer]));
        let mut saved = Vec::new();
        for number in 0..7 {
            saved.push(setup.save(&number.to_string(), "new"));
        }
        assert!(newer.exists() && !saved[0].exists());
        // Once more, although the first restore wasn't confirmed.
        let found = paths(restore());
        assert!(found.contains(&newer) && found.contains(&saved[6]));
        for number in 0..7 {
            setup.save(&number.to_string(), "new");
        }
        assert!(newer.exists() && saved[6].exists() && !saved[5].exists());
        assert_eq!(setup.old_files().len(), 2);

        // Neither do new codes delete anything, unless the person is sure.
        let (mut store, keys) = open(places, "new", &setup.device);
        let vault = fs::read(places.vault()).unwrap();
        let code = RecoveryCode::generate();
        let [old, new] = ["new", "newer"].map(SecretString::from);
        let refused = [
            change_code(places, &mut store, &keys.items, &code, false).err(),
            change_password(places, &old, &new, &setup.device, COST, Some(&code), false).err(),
        ];
        assert!(
            refused
                .iter()
                .all(|it| matches!(it, Some(Error::Refused(_))))
        );
        assert!(newer.exists() && setup.old_files().len() == 2);
        assert_eq!(fs::read(places.vault()).unwrap(), vault);

        let unfinished = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(unfinished.0.is_none() && setup.old_files().is_empty());
        assert!(store.kept_backups().is_empty() && !store.old_vaults_must_go());
        setup.save("last", "new");
        assert!(!newer.exists());
        let (mut store, keys) = open(places, "new", &setup.device);
        let unfinished = change_code(places, &mut store, &keys.items, &code, false).unwrap();
        assert!(unfinished.0.is_none());
    }

    /// Without any backups here, there is still the old vault.
    #[test]
    fn old_vaults_are_not_deleted_silently() {
        let setup = setup();
        let places = &setup.places;
        let elsewhere = places.folder.join("copy");
        fs::rename(&setup.backup, &elsewhere).unwrap();
        let (code, new) = (&setup.code, "new".into());
        restore(places, &elsewhere, code, &new, COST, false).unwrap();
        let [old, new] = ["new", "newer"].map(SecretString::from);
        let code = RecoveryCode::generate();
        let change =
            |sure| change_password(places, &old, &new, &setup.device, COST, Some(&code), sure);
        assert!(matches!(change(false), Err(Error::Refused(_))));
        assert_eq!(setup.old_files().len(), 1);
        assert!(change(true).unwrap().1.0.is_none());
        assert_eq!(setup.old_files().len(), 0);
    }

    #[test]
    fn a_crash_after_a_leaked_password_leaves_no_old_vault() {
        let setup = setup();
        let places = &setup.places;
        setup.restore(false).unwrap();
        let [old, new] = ["new", "newer"].map(SecretString::from);
        let key = RecoveryCode::generate().backup_key();
        let device = &setup.device.key;
        store::change_password(&places.vault(), &old, &new, device, COST, Some(&key)).unwrap();
        assert_eq!(setup.old_files().len(), 1);

        let (mut store, keys) = open(places, "newer", &setup.device);
        assert!(store.old_vaults_must_go());
        check_backups(places, &mut store, &keys.items).unwrap();
        assert_eq!(setup.old_files().len(), 0);
        let (store, _) = open(places, "newer", &setup.device);
        assert!(!store.old_vaults_must_go());
    }

    #[test]
    fn restored_vaults_know_the_replaced_codes() {
        let setup = setup();
        let places = &setup.places;
        let new = RecoveryCode::generate();
        let (mut store, keys) = open(places, "old", &setup.device);
        let _ = change_code(places, &mut store, &keys.items, &new, false).unwrap();
        // Such as one that couldn't be deleted then.
        let left_over = setup.save("left over", "old");
        let backup = backup::write(
            &places.backups,
            &new.backup_key(),
            &store.contents(&keys.items).unwrap(),
        )
        .unwrap();
        let password = "new".into();
        restore(places, &backup, &new, &password, COST, false).unwrap();
        let (mut store, keys) = open(places, "new", &setup.device);
        let replaced = store.replaced_backup_keys(&keys.items).unwrap();
        assert_eq!(replaced, [setup.code.backup_key()]);
        check_backups(places, &mut store, &keys.items).unwrap();
        assert!(!left_over.exists() && backup.exists());
    }

    #[test]
    fn damaged_vaults_are_not_backed_up() {
        let setup = setup();
        let (_, keys) = open(&setup.places, "old", &setup.device);
        let mut file = fs::read(setup.places.vault()).unwrap();
        *file.last_mut().unwrap() ^= 1;
        fs::write(setup.places.vault(), file).unwrap();
        fs::remove_file(&setup.backup).unwrap();
        let (mut store, lost) = Store::load_undamaged(&setup.places.vault(), &keys.items).unwrap();
        assert_eq!(lost.len(), 1);
        assert!(check_backups(&setup.places, &mut store, &keys.items).is_err());
        assert_eq!(backup::list(&setup.places.backups).unwrap(), []);
    }

    #[test]
    fn sign_ins_survive_a_new_password() {
        for new_code in [None, Some(RecoveryCode::generate())] {
            let setup = setup();
            let (places, device) = (&setup.places, &setup.device);
            let [old, new] = ["old", "new"].map(SecretString::from);
            let (_, keys) = open(places, "old", device);
            let mut all = open_sign_ins(places, &keys.sign_ins, &device.key).unwrap();
            all.put("https://example.com", b"cookie", &keys.sign_ins)
                .unwrap();

            let (keys, unfinished) =
                change_password(places, &old, &new, device, COST, new_code.as_ref(), false)
                    .unwrap();
            assert!(unfinished.0.is_none());
            let all = open_sign_ins(places, &keys.sign_ins, &device.key).unwrap();
            let cookies = all.get("https://example.com", &keys.sign_ins).unwrap();
            assert_eq!(cookies.unwrap().reveal(), b"cookie");
            assert!(store::unlock(&places.vault(), &old, &device.key).is_err());
        }
    }

    #[test]
    fn only_one_vault_at_a_time() {
        let (_folder, places) = places();
        let first = places.lock().unwrap();
        assert!(places.lock_within(Duration::from_millis(100)).is_err());
        // One that is ending is worth waiting for.
        let ending = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(first);
        });
        places.lock().unwrap();
        ending.join().unwrap();
    }
}
