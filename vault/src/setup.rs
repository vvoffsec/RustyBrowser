//! Making a vault, changing its password, and getting back in with the recovery code. Only the
//! vault's own window will do these things. The browser can't ask for them.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::backup::Backup;
use crate::crypto::{self, PasswordCost};
use crate::device::{self, DeviceSecret};
use crate::model::{About, Contents, Entry, History, Item, ItemId, now};
use crate::recovery::RecoveryCode;
use crate::secret::{Key, SecretBytes, SecretString};
use crate::sign_ins::SignIns;
use crate::store::{self, Keys, Store};
use crate::{Error, Result, backup, files, transfer};

/// How long the master password should take, for the person and for someone who guesses.
const TIME_FOR_PASSWORD: Duration = Duration::from_millis(500);
/// How long to wait for another vault program to end. After the browser crashed, the old one may
/// need a moment to notice.
const WAIT_FOR_OTHERS: Duration = Duration::from_secs(6);

/// Where a restored vault is made. A crash can leave this folder behind.
const RESTORED: &str = "restored";
/// Why [`change_password`] is refused until the person is sure.
pub const NOT_CONFIRMED: &str = "this deletes what is left from before a vault was restored";
/// Why [`delete_for_good`] is refused if all backups are gone. An unlock makes a new one.
pub const NO_BACKUP: &str = "no backup of this vault is in the folder for backups. Earlier ones may be \
     somewhere else now, and still have this. If you want to go on without them, lock the vault and \
     unlock it again, which makes a new one, and then try again";
/// Why [`restore`] is refused until the person agrees to a new device secret.
pub const DEVICE_LOST: &str =
    "the device secret doesn't work, and the person hasn't agreed to a new one";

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
        let mut options = File::options();
        options.create(true).truncate(false).write(true);
        files::never_wait(&mut options);
        let file = options.open(self.folder.join("in-use"))?;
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
/// If there are backups, it leaves them alone: see [`refuse_with_backups`].
pub fn create(
    places: &Places,
    password: &SecretString,
    device: &DeviceSecret,
    cost: PasswordCost,
    code: &RecoveryCode,
) -> Result<(Store, Keys)> {
    store::create(
        &places.vault(),
        password,
        &device.key,
        cost,
        &code.backup_key(),
        &Contents {
            history: History::begin(),
            ..Contents::default()
        },
    )
}

/// Comes before [`create`], and before anything is changed for it. If there are backups, the person may
/// have lost a vault and need [`restore`] instead, so they have to say that they want a new one.
pub fn refuse_with_backups(places: &Places) -> Result<()> {
    if backup::list(&places.backups)?.is_empty() {
        Ok(())
    } else {
        Err(Error::Refused("there are backups of a vault"))
    }
}

/// What the person should hear about the backups, old vaults, saved sign-ins and the device secret.
#[derive(Debug, Default)]
#[must_use]
pub struct Notices {
    /// Why the newest backup doesn't have everything. The next unlock tries again.
    pub no_new_backup: Option<Error>,
    /// Why something is still here that should be gone: backups that an earlier code opens, or old
    /// vaults. The next unlock tries again.
    pub not_removed: Option<Error>,
    /// Backups that seem to be newer than this vault, of a code that it doesn't know. So this may be
    /// an older vault that somebody put back, whose code isn't the one that the person uses now.
    pub of_unknown_codes: Vec<PathBuf>,
    /// Backups of this vault that somebody copied or renamed. Their names don't say when they were
    /// made, but [`Backup::made`] does.
    pub renamed: Vec<Backup>,
    /// Backups that the recovery code opens, but that aren't older states of this vault. The vault
    /// never removes them. The person can restore them, or move them away.
    pub foreign: Vec<PathBuf>,
    /// The same, but an earlier code opens them, so somebody who knows that one can read them.
    pub foreign_of_earlier_codes: Vec<PathBuf>,
    /// Files in the folder for backups that can't be read or are damaged, if there was an earlier code:
    /// it may open them, but nobody can tell.
    pub unreadable: Vec<PathBuf>,
    /// Backups that have something that a restored vault lacks, or an older one that somebody put back,
    /// until [`confirm_restore`]. After that, they are older states like any other, and go in time.
    pub with_more: Vec<Backup>,
    /// Exports that never finished. Their files may have passwords without encryption.
    pub unfinished_exports: Vec<PathBuf>,
    /// The saved sign-ins don't fit this vault, and stay until the person decides: see
    /// [`crate::desk::Command::ForgetSignIns`].
    pub sign_ins_do_not_fit: bool,
    /// Their file can't be read right now, or is something else.
    pub sign_ins_are_unreadable: bool,
    /// The file with the device secret wouldn't open this vault at the next start: see
    /// [`crate::desk::Command::RepairDevice`].
    pub device_does_not_fit: bool,
    /// The vault is open, but its file is gone.
    pub vault_is_missing: bool,
    /// Why the vault can't be opened, if the window wouldn't say it otherwise. The person hears it each
    /// time, until the vault opens.
    pub not_usable: Option<Error>,
    /// The vault has just opened from its file, so the last two are over.
    pub has_opened: bool,
}

impl Notices {
    /// What belongs in [`Unfinished`]. The next unlock says the rest again.
    fn finished(self) -> Result<()> {
        let unread = (!self.unreadable.is_empty()).then_some(Error::Damaged("a backup"));
        let problem = self.no_new_backup.or(self.not_removed).or(unread);
        problem.map_or(Ok(()), Err)
    }
}

/// Changes the master password of the vault that was in `file`. An error means that the old one is still
/// right. Refused if the new one is the same.
///
/// If the old one may have leaked, pass a new recovery code that the person has written down and
/// confirmed. Then the old password, the old code, and copies of the old file are of no use for
/// anything that is saved from now on, and everything here that they open is removed.
///
/// That includes what is left from before a vault was restored. So with a new code this is refused
/// until [`confirm_restore`], unless `nothing_is_missing` says that the person is sure. The same goes if a
/// backup has more than the vault.
///
/// There is no way to change only the code. An older vault file has the older code in it, and must
/// not open with the password that the person uses now.
#[expect(
    clippy::too_many_arguments,
    reason = "each of them is about something else"
)]
pub fn change_password(
    places: &Places,
    file: &[u8],
    old: &SecretString,
    new: &SecretString,
    device: &DeviceSecret,
    cost: PasswordCost,
    new_code: Option<&RecoveryCode>,
    nothing_is_missing: bool,
) -> Result<(Store, Keys, Unfinished)> {
    let path = places.vault();
    let Some(new_code) = new_code else {
        let (store, keys) = store::change_password(&path, file, old, new, &device.key, cost, None)?;
        return Ok((store, keys, Unfinished(None)));
    };
    let old_keys = store::open_keys(file, old, &device.key)?;
    let store = Store::parse(&path, file, &old_keys.items)?;
    if !nothing_is_missing {
        let key = store.backup_key(&old_keys.items)?;
        let contents = store.contents(&old_keys.items)?;
        let newest = newest(places, &store, &key)?;
        if !is_confirmed(places, &store)? || newest.is_some_and(|it| is_newer(&it, &key, &contents))
        {
            return Err(Error::Refused(NOT_CONFIRMED));
        }
    }
    // Broken sign-ins are no reason to keep a password that may have leaked.
    let sign_ins = open_sign_ins(places, &old_keys.sign_ins, &device.key);
    let backup_key = new_code.backup_key();
    let (mut store, keys) =
        store::change_password(&path, file, old, new, &device.key, cost, Some(&backup_key))?;

    // Each of these happens even if another one fails.
    let results = [
        sign_ins
            .and_then(|mut all| all.change_key(&old_keys.sign_ins, &keys.sign_ins))
            .or_else(|_| remove_sign_ins(places)),
        check_backups(places, &mut store, &keys.items).and_then(Notices::finished),
    ];
    let problem = results.into_iter().find_map(Result::err);
    Ok((store, keys, Unfinished(problem)))
}

/// Finishes what a crash may have interrupted. Call this after each unlock. It makes sure that the
/// newest backup has everything and fits the recovery code, that no backup of this vault is left that
/// an earlier code opens (unless a restore isn't confirmed yet), and that old vaults are gone if they
/// have to be. Show the person what it returns. An error means that there is no new backup,
/// and that nobody could look at the others.
pub fn check_backups(places: &Places, store: &mut Store, items_key: &Key) -> Result<Notices> {
    let backups = check_newest(places, store, items_key);
    let mut removed = Ok(());
    if store.old_vaults_must_go() {
        removed = remove_old_vaults(places).and_then(|()| store.old_vaults_are_gone(items_key));
    }
    let mut notices = backups?;
    notices.not_removed = notices.not_removed.or(removed.err());
    Ok(notices)
}

fn check_newest(places: &Places, store: &mut Store, items_key: &Key) -> Result<Notices> {
    let key = store.backup_key(items_key)?;
    let replaced = store.replaced_backup_keys(items_key)?;
    let mut contents = store.contents(items_key)?;
    let found = backup::look(&places.backups, &key, &replaced)?;
    let newest = (found.own.iter()).find(|backup| contents.history.has(backup));
    let mut written = Ok(());
    if !backup::is_current(newest, &key, &contents) {
        if newest.is_some_and(|it| is_newer(it, &key, &contents)) {
            contents.history = as_restored(places, &found.own, &key, &replaced, &contents)?;
            // Before there is a new one that hides this.
            written = store.set_history(contents.history.clone(), items_key);
        }
        if written.is_ok() {
            written = backup::write(&places.backups, &key, &contents).map(drop);
        }
    }
    let history = &contents.history;
    let mut removed = Ok(());
    // Not without a new one, because those of earlier codes may be all that is left.
    if written.is_ok() && !history.keeps_before && !replaced.is_empty() {
        removed = backup::remove_made_with(&places.backups, &replaced, history);
    }
    // Without an earlier code, they do no harm until something has to go.
    let unreadable = if replaced.is_empty() {
        Vec::new()
    } else {
        found.unreadable.clone()
    };
    let mut of_earlier_codes = Vec::new();
    for key in &replaced {
        of_earlier_codes.extend(backup::foreign(&places.backups, key, history)?);
    }
    Ok(Notices {
        no_new_backup: written.err(),
        not_removed: removed.err(),
        of_unknown_codes: found.of_unknown_codes(store.made()),
        renamed: (found.own.into_iter())
            .filter(|backup| backup.is_renamed && history.has(backup))
            .collect(),
        foreign: backup::foreign(&places.backups, &key, history)?,
        foreign_of_earlier_codes: of_earlier_codes,
        unreadable,
        with_more: with_more(places, &key, &replaced, &contents)?,
        unfinished_exports: transfer::unfinished_exports(&places.folder),
        // The session finds out about these.
        sign_ins_do_not_fit: false,
        sign_ins_are_unreadable: false,
        device_does_not_fit: false,
        vault_is_missing: false,
        not_usable: None,
        has_opened: false,
    })
}

/// Whether the newest backup has something that the vault lacks: either the last change came without a
/// backup, or somebody put back an older vault. Those from before a restore are in [`with_more`].
fn is_newer(newest: &Backup, key: &Key, contents: &Contents) -> bool {
    newest.line == contents.history.line && newest.open(key).is_ok_and(|it| has_more(&it, contents))
}

/// The newest backup of this vault.
fn newest(places: &Places, store: &Store, key: &Key) -> Result<Option<Backup>> {
    let own = backup::look(&places.backups, key, &[])?.own;
    Ok(own.into_iter().find(|backup| store.history().has(backup)))
}

/// The history of an older vault that somebody put back. It's the same as if the person had restored
/// the backup of that state, so nothing newer goes before they say that nothing is missing.
fn as_restored(
    places: &Places,
    own: &[Backup],
    key: &Key,
    replaced: &[Key],
    contents: &Contents,
) -> Result<History> {
    let mut all = own.to_vec();
    for key in replaced {
        all.extend(backup::look(&places.backups, key, &[])?.own);
    }
    let known = || all.iter().filter(|it| contents.history.has(it));
    let same = known().find(|it| it.open(key).is_ok_and(|it| !has_more(&it, contents)));
    // The first one stands for the restored one: see [`with_more`].
    let mut before = vec![same.map_or([0; 32], |it| it.salt)];
    let salts = known().map(|it| it.salt);
    for salt in salts.chain(contents.history.before.iter().copied()) {
        if !before.contains(&salt) {
            before.push(salt);
        }
    }
    Ok(History {
        before,
        keeps_before: true,
        ..History::begin()
    })
}

/// Backups from before a restore that have something the vault lacks, until the person has confirmed it.
/// The restore says it too, but nobody remembers that for days.
fn with_more(
    places: &Places,
    key: &Key,
    replaced: &[Key],
    contents: &Contents,
) -> Result<Vec<Backup>> {
    let history = &contents.history;
    if !history.keeps_before {
        return Ok(Vec::new());
    }
    let mut own = backup::look(&places.backups, key, &[])?.own;
    // The restored one, and older states of it, only have what was deleted or changed since. If it
    // isn't here, nobody can tell which those are, so they count too.
    let restored = own
        .iter()
        .find(|it| history.before.first() == Some(&it.salt));
    let restored = restored
        .cloned()
        .and_then(|it| Some((it.open(key).ok()?, it.number)));
    if let Some((Contents { history, .. }, number)) = &restored {
        own.retain(|it| it.number > *number || !history.may_remove(it));
    }
    // What the restored one had too was only changed or deleted since.
    let is_missed = |it: &Contents| {
        has_more(it, contents)
            && restored
                .as_ref()
                .is_none_or(|(chosen, _)| has_more(it, chosen))
    };
    let mut all: Vec<_> = own.into_iter().map(|it| (it, key)).collect();
    for key in replaced {
        let own = backup::look(&places.backups, key, &[])?.own;
        all.extend(own.into_iter().map(|it| (it, key)));
    }
    all.retain(|(backup, key)| {
        history.before.contains(&backup.salt) && backup.open(key).is_ok_and(|it| is_missed(&it))
    });
    // Copies come right after each other.
    all.dedup_by(|(one, _), (other, _)| one.is_copy_of(other));
    Ok(all.into_iter().map(|(backup, _)| backup).collect())
}

/// Removes the vaults and device secrets that [`restore`] set aside, and lets old backups go as
/// usual. Only do this once the person has looked and is sure that nothing is missing.
pub fn confirm_restore(places: &Places, store: &mut Store, items_key: &Key) -> Result<Unfinished> {
    store.confirm_restore(items_key)?;
    // Otherwise the newest backup could have more once again, such as what was deleted when there could be
    // no backup. The check tries again if this fails.
    let (key, contents) = (store.backup_key(items_key)?, store.contents(items_key)?);
    let _ = backup::write(&places.backups, &key, &contents);
    let finished = check_backups(places, store, items_key).and_then(Notices::finished);
    Ok(Unfinished(finished.err()))
}

/// False if a vault was restored and [`confirm_restore`] hasn't come yet.
pub fn is_confirmed(places: &Places, store: &Store) -> Result<bool> {
    let has_old_vaults = !store.old_vaults_must_go() && files::has_old(&places.vault())?;
    Ok(!has_old_vaults && !store.history().keeps_before)
}

/// What [`delete_for_good`] did. Except for `Done`, everything is as after any unlock.
#[derive(Debug, PartialEq, Eq)]
pub enum Deletion {
    Done,
    /// Foreign backups are never removed: see [`Notices::foreign`]. These have the item, or are damaged
    /// so that nobody can tell. All other files that can't be read are here too, and what is left of a
    /// restore if it can't be removed. The person has to move them away first.
    InForeignBackups(Vec<PathBuf>),
    /// Only the backups that would go still have these: other items that were deleted before, or versions
    /// of some that still exist. Refused until `although_last_copies` says that the person knows.
    LastCopies(Vec<LastCopy>),
}

/// Something that only the backups have that [`delete_for_good`] would remove.
#[derive(Debug, PartialEq, Eq)]
pub struct LastCopy {
    pub about: About,
    /// The vault or a backup that stays has another version of it, but not everything from this one.
    pub other_stays: bool,
}

/// Removes an item from the vault and from all backups of this vault, by removing those that have it.
/// A new one without it is made and checked before that. Refused until [`confirm_restore`], because
/// what was set aside may have the item too, and must stay until then.
///
/// The vault comes last. So after an error the item is still there, and the person can try again.
///
/// A backup also counts if another item in it has the same password, an older one of them or the same
/// passkey, or the same note if there is no password. The person may have imported the same login
/// twice. And it counts if it has another version of the item, or a deleted one that looks the same,
/// with whatever secrets. What the vault itself still has elsewhere never counts.
pub fn delete_for_good(
    places: &Places,
    store: &mut Store,
    items_key: &Key,
    id: ItemId,
    although_last_copies: bool,
) -> Result<Deletion> {
    // Before anything is removed for a change that can't be saved.
    store.check_file()?;
    let key = store.backup_key(items_key)?;
    if newest(places, store, &key)?.is_none() {
        return Err(Error::Refused(NO_BACKUP));
    }
    // Old vaults and backups of earlier codes may have it too. This can also find a newer backup, or make
    // one and push out the oldest, so it comes before anybody looks at what is lost.
    let notices = check_backups(places, store, items_key)?;
    if !is_confirmed(places, store)? {
        return Err(Error::Refused(
            "older backups may have something that is missing here. Look at the settings, say there \
             that everything is there, and then try again",
        ));
    }
    let mut contents = store.contents(items_key)?;
    let place = (contents.items.iter()).position(|entry| entry.id == id);
    let gone = contents.items.remove(place.ok_or(Error::NotFound)?);
    let ids: HashSet<ItemId> = contents.items.iter().map(|entry| entry.id).collect();
    let stays: HashSet<&[u8]> = (contents.items.iter())
        .flat_map(|entry| secrets(&entry.item, true))
        .collect();
    // Next to a password, many logins may share a note such as "work".
    let has_password =
        matches!(&gone.item, Item::Login(login) if !login.password.reveal().is_empty());
    let mut unwanted = secrets(&gone.item, !has_password);
    unwanted.retain(|secret| !stays.contains(secret));
    let about = gone.item.about();
    let has_it = |other: &Contents| {
        other.items.iter().any(|entry| {
            let secrets = secrets(&entry.item, true);
            entry.id == id
                || secrets.iter().any(|secret| unwanted.contains(secret))
                || !ids.contains(&entry.id)
                    && secrets.iter().any(|secret| !stays.contains(secret))
                    && (entry.id.family() == id.family()
                        || entry.item.about().look() == about.look())
        })
    };
    let replaced = store.replaced_backup_keys(items_key)?;
    let found = backup::look(&places.backups, &key, &replaced)?;
    let mut in_the_way = found.all_unreadable();
    // The disk may fail after the start of a backup, which is all that was read until now.
    let own = (found.own.into_iter()).filter(|it| store.history().has(it));
    let own = own.map(|it| it.path);
    in_the_way.extend(own.filter(|it| backup::may_have(it, &key, has_it).is_err()));
    for key in [&key].into_iter().chain(&replaced) {
        for path in backup::foreign(&places.backups, key, store.history())? {
            if backup::may_have(&path, key, has_it).unwrap_or(true) {
                in_the_way.push(path);
            }
        }
    }
    // A restore that a crash stopped may have it too.
    in_the_way.extend(
        left_overs(places)?
            .into_iter()
            .filter(|it| remove_left_over(it).is_err()),
    );
    if !in_the_way.is_empty() {
        return Ok(Deletion::InForeignBackups(in_the_way));
    }
    notices.finished()?;
    if !although_last_copies {
        let lost = last_copies(places, &key, &gone, &contents, has_it)?;
        if !lost.is_empty() {
            return Ok(Deletion::LastCopies(lost));
        }
    }
    // This doesn't push out others, as nobody would have named what is in them.
    backup::add(&places.backups, &key, &contents)?;
    backup::remove_with(&places.backups, &key, store.history(), has_it)?;
    store.remove(id, items_key)?;
    Ok(Deletion::Done)
}

/// The password of a login, its older ones and its note, or the key of a passkey.
fn secrets(item: &Item, with_note: bool) -> Vec<&[u8]> {
    match item {
        Item::Login(login) => {
            let older = login.previous.iter().map(|it| &it.password);
            let note = with_note.then_some(&login.note);
            let all = older.chain([&login.password]).chain(note);
            all.map(|it| it.reveal().as_bytes())
                .filter(|it| !it.is_empty())
                .collect()
        }
        Item::Passkey(passkey) => vec![passkey.private_key.reveal()],
        Item::NeverSave { .. } => Vec::new(),
    }
}

/// What only those backups still have that [`delete_for_good`] would remove, the newest version of each
/// item. Only for when no foreign one is among those.
fn last_copies(
    places: &Places,
    key: &Key,
    gone: &Entry,
    remaining: &Contents,
    goes: impl Fn(&Contents) -> bool,
) -> Result<Vec<LastCopy>> {
    let mut lost: Vec<Entry> = Vec::new();
    let mut kept = Vec::new();
    let going = Known::new(std::slice::from_ref(gone));
    let staying = Known::new(&remaining.items);
    for backup in backup::look(&places.backups, key, &[])?.own {
        let contents = match backup.open(key) {
            // Nobody can tell what was in it.
            Err(Error::Damaged(_)) => continue,
            result => result?,
        };
        if !goes(&contents) {
            kept.push(backup);
            continue;
        }
        lost.extend(contents.items.into_iter().filter(|entry| {
            entry.id != gone.id
                && !matches!(entry.item, Item::NeverSave { .. })
                && !going.has_all(entry)
                && !staying.has_all(entry)
        }));
    }
    let mut stay: HashSet<_> = remaining.items.iter().map(|it| it.id.family()).collect();
    for backup in kept {
        if lost.is_empty() {
            break;
        }
        let contents = backup.open(key)?;
        let known = Known::new(&contents.items);
        lost.retain(|entry| !known.has_all(entry));
        stay.extend(contents.items.iter().map(|it| it.id.family()));
    }
    // The newest backups came first.
    let mut named = HashSet::new();
    let newest = lost.iter().filter(|entry| named.insert(entry.id));
    Ok(newest
        .map(|entry| LastCopy {
            about: entry.item.about(),
            other_stays: stay.contains(&entry.id.family()),
        })
        .collect())
}

/// Items in an order that finds one of many at once.
struct Known<'a> {
    by_id: HashMap<ItemId, &'a Item>,
    by_look: HashMap<About, Vec<&'a Item>>,
}

impl<'a> Known<'a> {
    fn new(entries: &'a [Entry]) -> Self {
        let mut by_look: HashMap<_, Vec<_>> = HashMap::new();
        for Entry { item, .. } in entries {
            by_look.entry(item.about()).or_default().push(item);
        }
        Self {
            by_id: by_id(entries),
            by_look,
        }
    }

    /// Whether one item has everything from another state of it, or from a copy, such as after importing
    /// the same login twice. Different logins can have the same user name or password, so a copy has to
    /// look the same.
    fn has_all(&self, entry: &Entry) -> bool {
        let has_it = |item: &&Item| !lacks(item, &entry.item);
        self.by_id.get(&entry.id).is_some_and(has_it)
            || (self.by_look.get(&entry.item.about())).is_some_and(|all| all.iter().any(has_it))
    }
}

fn by_id(entries: &[Entry]) -> HashMap<ItemId, &Item> {
    entries.iter().map(|it| (it.id, &it.item)).collect()
}

fn remove_old_vaults(places: &Places) -> Result<()> {
    let results = [
        files::remove_old(&places.vault()),
        device::remove_old(&places.folder),
        left_overs(places).and_then(|all| all.iter().try_for_each(|it| remove_left_over(it))),
    ];
    results.into_iter().collect()
}

/// The folders of restores that a crash stopped, also if a later one had to move it out of the way.
fn left_overs(places: &Places) -> Result<Vec<PathBuf>> {
    let aside = format!("{RESTORED}{}", files::IN_THE_WAY);
    let mut found = Vec::new();
    for entry in fs::read_dir(&places.folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == RESTORED || name.as_encoded_bytes().starts_with(aside.as_bytes()) {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// An error means that a vault may still be in there. A restore makes no folders inside, so those are
/// from somebody else and may stay.
fn remove_left_over(folder: &Path) -> Result<()> {
    remove_folder(folder).or_else(|error| {
        // Behind a link are other people's files.
        if !fs::symlink_metadata(folder)?.is_dir() {
            return Err(error);
        }
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    })
}

/// Opens the saved sign-ins. If they are damaged, it starts again without any, because all that is
/// lost is having to sign in again.
///
/// If they are of another vault, this fails with [`Error::WrongKey`], and the file stays: somebody may
/// have put their own vault in place of the person's, to get the next sign-ins. See
/// [`remove_sign_ins`].
pub fn open_sign_ins(places: &Places, key: &Key, device: &Key) -> Result<SignIns> {
    let path = places.sign_ins();
    // An earlier key may still open what a crash has left.
    files::without_left_over(&path)?;
    match SignIns::open(&path, key, device) {
        Err(Error::Damaged(_)) => {
            remove(&path)?;
            SignIns::open(&path, key, device)
        }
        result => result,
    }
}

/// For when the person wants them gone, or has made another vault.
pub fn remove_sign_ins(places: &Places) -> Result<()> {
    let path = places.sign_ins();
    remove(&path)?;
    files::without_left_over(&path)?;
    match files::sync_folder_of(&path) {
        // Without the folder, there was nothing to remove.
        Err(Error::NotFound) => Ok(()),
        result => result,
    }
}

/// What [`restore`] did.
#[derive(Debug)]
pub struct Restored {
    pub device: DeviceSecret,
    pub keys: Keys,
    /// The backup that was restored. Tell the person when it was made, above all if it was renamed.
    pub backup: Backup,
    /// Backups that this code or an earlier one opens, and that are newer than the one that was
    /// restored, or have something that it lacks. Show them to the person before asking whether
    /// anything is missing: after [`confirm_restore`], they count as older states of this vault.
    pub other_backups: Vec<Backup>,
    /// Backups that need another code. The person may have one that replaced this code.
    pub of_unknown_codes: Vec<PathBuf>,
}

/// Makes a new vault from a backup, for when the master password is forgotten, the vault is
/// damaged, or the security chip or the Windows password was reset.
///
/// The backup may be older than what was here. So the old vault stays beside the new one under
/// another name, and all backups from before stay as well, until [`confirm_restore`].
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
    let (backup, mut contents) = backup::read(backup, &code.backup_key())?;
    let (other_backups, of_unknown_codes) = remember_others(places, &backup, code, &mut contents)?;
    // The clock may have been wrong, and nothing is newer than now.
    for entry in &mut contents.items {
        entry.changed = entry.changed.min(now());
    }
    // Everything is finished in a folder of its own before anything here changes.
    let new = places.folder.join(RESTORED);
    remove_folder(&new).or_else(|_| files::move_out_of_the_way(&new))?;
    files::make_private_folder(&new)?;
    let result = restore_in(
        places,
        &new,
        &mut contents,
        code,
        password,
        cost,
        may_replace_device,
    );
    // Nobody needs it any more, and the next restore tries again.
    let _ = remove_folder(&new);
    let (device, keys) = result?;
    Ok(Restored {
        device,
        keys,
        backup,
        other_backups,
        of_unknown_codes,
    })
}

/// Adds what the vault has to know about the other backups to the contents of the `chosen` one, and
/// begins its own history. Returns those that the person may miss something of, and those of unknown
/// codes.
fn remember_others(
    places: &Places,
    chosen: &Backup,
    code: &RecoveryCode,
    contents: &mut Contents,
) -> Result<(Vec<Backup>, Vec<PathBuf>)> {
    // Of the vault that made the chosen one.
    let earlier = std::mem::replace(&mut contents.history, History::begin());
    contents.history.before.push(chosen.salt);
    let mut keys = vec![code.backup_key()];
    add_keys(&mut keys, &contents.replaced_backup_keys);
    let mut others: Vec<Backup> = Vec::new();
    let mut done = 0;
    // The list grows if another computer has replaced more codes.
    while let Some(key) = keys.get(done) {
        let found = backup::look(&places.backups, key, &[])?;
        // Those that can't be read now may be readable again later. Then they are foreign too.
        contents.history.keeps_before |= !found.own.is_empty() || !found.unreadable.is_empty();
        let mut more = Vec::new();
        for (place, backup) in found.own.into_iter().enumerate() {
            // One that doesn't open stays foreign, as nobody has heard what is in it.
            let Ok(mut other) = backup.open(key) else {
                continue;
            };
            contents.history.before.push(backup.salt);
            more.append(&mut other.replaced_backup_keys);
            // Older states only have what was deleted since. Others may have something from another
            // computer, or from before a restore that nobody has confirmed. So may the newest one,
            // if the whole vault was copied to another computer, and all of earlier codes, because
            // those should be gone.
            let is_older_state = done == 0 && place > 0 && earlier.may_remove(&backup);
            let is_missed = if backup.number > chosen.number {
                !(other.logins_and_passkeys()).eq(contents.logins_and_passkeys())
            } else {
                !is_older_state && has_more(&other, contents)
            };
            if is_missed && !others.iter().any(|it| it.is_copy_of(&backup)) {
                others.push(backup);
            }
        }
        add_keys(&mut keys, &more);
        done += 1;
    }
    let replaced = keys.split_off(1);
    contents.replaced_backup_keys = replaced.iter().map(|key| key.bytes().into()).collect();
    let unknown = backup::look(&places.backups, &keys[0], &replaced)?.of_unknown_codes(0);
    Ok((others, unknown))
}

/// Adds those that aren't there yet.
fn add_keys(keys: &mut Vec<Key>, more: &[SecretBytes]) {
    for bytes in more {
        if let Some(key) = Key::from_slice(bytes.reveal())
            && !keys.contains(&key)
        {
            keys.push(key);
        }
    }
}

/// Whether `other` has something that `chosen` lacks. The times don't matter: a later change on
/// another computer may have been to something else, such as the note, and clocks can be wrong.
fn has_more(other: &Contents, chosen: &Contents) -> bool {
    let chosen = by_id(&chosen.items);
    (other.logins_and_passkeys())
        .any(|entry| (chosen.get(&entry.id)).is_none_or(|item| lacks(item, &entry.item)))
}

pub fn lacks(chosen: &Item, other: &Item) -> bool {
    let (Item::Login(chosen), Item::Login(other)) = (chosen, other) else {
        return chosen != other;
    };
    let is_it = |password: &SecretString| *password == other.password;
    let has_password = other.password.reveal().is_empty()
        || is_it(&chosen.password)
        || chosen.previous.iter().any(|it| is_it(&it.password));
    let has_name = other.username.is_empty() || chosen.username == other.username;
    let has_note = other.note.reveal().is_empty() || chosen.note == other.note;
    let addresses: HashSet<_> = chosen.addresses.iter().collect();
    let has_addresses = other.addresses.iter().all(|it| addresses.contains(it));
    !(has_password && has_name && has_note && has_addresses)
}

fn restore_in(
    places: &Places,
    new: &Path,
    contents: &mut Contents,
    code: &RecoveryCode,
    password: &SecretString,
    cost: PasswordCost,
    may_replace_device: bool,
) -> Result<(DeviceSecret, Keys)> {
    let (device, is_new) = match device::load(&places.folder) {
        Ok(device) => (device, false),
        // Another computer, where nothing can be lost.
        Err(Error::NotFound) if !places.has_vault() => (device::create(new)?, true),
        Err(_) if may_replace_device => {
            // The old secret stays until the person confirms it.
            contents.history.keeps_before = true;
            (device::create(new)?, true)
        }
        Err(_) => {
            return Err(Error::Refused(DEVICE_LOST));
        }
    };
    let vault = new.join("vault");
    let backup_key = code.backup_key();
    let (_, keys) = store::create(&vault, password, &device.key, cost, &backup_key, contents)?;

    // A crash between these two leaves the old vault with a new secret. Then the recovery code
    // is needed once more, but nothing is lost.
    if is_new {
        device::put_in_place(new, &places.folder)?;
    }
    files::put_in_place(&vault, &places.vault())?;
    Ok((device, keys))
}

fn remove_folder(path: &Path) -> Result<()> {
    // A file in its place would be in the way as well.
    remove(path).or_else(|_| Ok(fs::remove_dir_all(path)?))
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
    use crate::model::{Address, Algorithm, Login, Matching, Passkey};

    const COST: PasswordCost = PasswordCost::FOR_TESTS;

    fn change_password(
        places: &Places,
        old: &SecretString,
        new: &SecretString,
        device: &DeviceSecret,
        cost: PasswordCost,
        code: Option<&RecoveryCode>,
        sure: bool,
    ) -> Result<(Keys, Unfinished)> {
        let file = store::read(&places.vault())?;
        super::change_password(places, &file, old, new, device, cost, code, sure)
            .map(|(_, keys, unfinished)| (keys, unfinished))
    }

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
        let device = device::create(&places.folder).unwrap();
        let code = RecoveryCode::generate();
        create(&places, &"old".into(), &device, COST, &code).unwrap();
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

        /// Copies a backup into the folder for backups.
        fn bring(&self, backup: &Path) -> PathBuf {
            let copy = self.places.backups.join(backup.file_name().unwrap());
            fs::copy(backup, &copy).unwrap();
            copy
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

        fn change_code(&self, old: &str, new: &str, code: &RecoveryCode) {
            let (old, new) = (old.into(), new.into());
            let code = Some(code);
            let (_, unfinished) =
                change_password(&self.places, &old, &new, &self.device, COST, code, false).unwrap();
            assert!(unfinished.0.is_none());
        }

        /// What an unlock does.
        fn check(&self, password: &str) -> Notices {
            let (mut store, keys) = open(&self.places, password, &self.device);
            check_backups(&self.places, &mut store, &keys.items).unwrap()
        }

        /// Sorted, because names from the same second are in no order.
        fn codes_that_open_backups(&self, codes: &[&RecoveryCode]) -> Vec<usize> {
            let backups = backup::list(&self.places.backups).unwrap();
            let fitting = backups.iter().map(|backup| {
                (codes.iter())
                    .position(|code| backup::open(&backup.path, code).is_ok())
                    .unwrap()
            });
            let mut fitting: Vec<_> = fitting.collect();
            fitting.sort();
            fitting
        }
    }

    /// Restores the backup on a second computer, which saves three logins of its own. Returns its
    /// backups.
    fn another_computer(first: &Setup) -> Vec<PathBuf> {
        let (folder, places) = places();
        let restored = restore(
            &places,
            &first.backup,
            &first.code,
            &"x".into(),
            COST,
            false,
        );
        let other = Setup {
            _folder: folder,
            places,
            device: restored.unwrap().device,
            code: RecoveryCode::parse(first.code.words().reveal()).unwrap(),
            backup: first.backup.clone(),
            contents: Contents::default(),
        };
        let paths = ["phone", "shop", "club"].map(|name| other.save(name, "x"));
        // Elsewhere, as the folder of the second one goes away.
        let elsewhere = first.places.folder.join("elsewhere");
        files::make_private_folder(&elsewhere).unwrap();
        let copy = |path: PathBuf| {
            let copy = elsewhere.join(path.file_name().unwrap());
            fs::copy(path, &copy).unwrap();
            copy
        };
        paths.map(copy).into()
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
            let loaded = device::load(&setup.places.folder).unwrap();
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
        assert!(matches!(
            refuse_with_backups(places),
            Err(Error::Refused(_))
        ));
        create(places, &"x".into(), &setup.device, COST, &code).unwrap();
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
        // Names don't matter.
        let renamed = places.backups.join("mine");
        fs::copy(&setup.backup, &renamed).unwrap();
        setup.change_code("old", "new", &new);
        assert_eq!(setup.codes_that_open_backups(&codes), [1, 2]);
        assert!(!renamed.exists());
        let [old, password] = ["new", "newer"].map(SecretString::from);
        let (device, code) = (&setup.device, Some(&setup.code));
        assert!(change_password(places, &old, &password, device, COST, code, false).is_err());
        assert_eq!(setup.codes_that_open_backups(&codes), [1, 2]);
    }

    #[test]
    fn a_crash_between_the_vault_and_the_backups_is_repaired() {
        let setup = setup();
        let places = &setup.places;
        let new = RecoveryCode::generate();
        let codes = [&setup.code, &new];
        let [old, password] = ["old", "new"].map(SecretString::from);
        let (device, code) = (&setup.device.key, new.backup_key());
        store::change_password(
            &places.vault(),
            &store::read(&places.vault()).unwrap(),
            &old,
            &password,
            device,
            COST,
            Some(&code),
        )
        .unwrap();
        let (mut store, keys) = open(places, "new", &setup.device);
        let key = &keys.items;
        assert_eq!(setup.codes_that_open_backups(&codes), [0]);

        // Twice, because there may be a crash before the old ones are removed.
        for _ in 0..2 {
            let _ = check_backups(places, &mut store, key).unwrap();
            assert!(!setup.codes_that_open_backups(&codes).contains(&0));
            backup::write(&places.backups, &setup.code.backup_key(), &setup.contents).unwrap();
            backup::write(&places.backups, &new.backup_key(), &setup.contents).unwrap();
        }
        let _ = check_backups(places, &mut store, key).unwrap();
        assert!(!setup.codes_that_open_backups(&codes).contains(&0));

        // Neither damaged nor outdated ones count, and a missing folder is no problem.
        let newest = backup::list(&places.backups).unwrap().remove(0).path;
        store.put(None, &login("later"), key).unwrap();
        let _ = check_backups(places, &mut store, key).unwrap();
        let again = backup::list(&places.backups).unwrap();
        assert!(again[0].path != newest);
        assert_eq!(backup::open(&again[0].path, &new).unwrap().items.len(), 2);
        // Nothing to do.
        let _ = check_backups(places, &mut store, key).unwrap();
        assert_eq!(backup::list(&places.backups).unwrap(), again);
        let newest = backup::list(&places.backups).unwrap().remove(0).path;
        fs::write(&newest, "").unwrap();
        let _ = check_backups(places, &mut store, key).unwrap();
        let found = backup::look(&places.backups, &new.backup_key(), &[]).unwrap();
        let again = &found.own[0].path;
        assert!(*again != newest && backup::open(again, &new).is_ok());
        fs::remove_dir_all(&places.backups).unwrap();
        let _ = check_backups(places, &mut store, key).unwrap();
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
        let newer = ["two", "three"].map(|name| setup.save(name, "old"));
        let restore = || {
            let new = "new".into();
            restore(places, &setup.backup, &setup.code, &new, COST, false).unwrap()
        };
        let paths = |restored: Restored| -> Vec<PathBuf> {
            let backups = restored.other_backups.into_iter();
            backups.map(|backup| backup.path).collect()
        };
        assert!(paths(restore()).iter().eq(newer.iter().rev()));
        let mut saved = Vec::new();
        for number in 0..10 {
            saved.push(setup.save(&number.to_string(), "new"));
        }
        assert!(newer.iter().all(|path| path.exists()));
        assert!(!saved[4].exists() && saved[5].exists());
        // Once more, although the first restore wasn't confirmed.
        let found = paths(restore());
        assert_eq!(found.len(), 7);
        for number in 0..10 {
            setup.save(&number.to_string(), "new");
        }
        assert!(found.iter().all(|path| path.exists()));
        assert_eq!(setup.old_files().len(), 2);

        // Neither does a new code delete anything, unless the person is sure.
        let (mut store, keys) = open(places, "new", &setup.device);
        let vault = fs::read(places.vault()).unwrap();
        let code = RecoveryCode::generate();
        let [old, new] = ["new", "newer"].map(SecretString::from);
        let refused = change_password(places, &old, &new, &setup.device, COST, Some(&code), false);
        assert!(matches!(refused, Err(Error::Refused(_))));
        assert!(newer[0].exists() && setup.old_files().len() == 2);
        assert_eq!(fs::read(places.vault()).unwrap(), vault);

        let unfinished = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(unfinished.0.is_none() && setup.old_files().is_empty());
        assert!(!store.history().keeps_before && !store.old_vaults_must_go());
        setup.save("last", "new");
        assert!(!newer[0].exists());
        setup.change_code("new", "newer", &code);
    }

    #[test]
    fn what_a_restored_vault_lacks_is_named_until_it_is_confirmed() {
        let setup = setup();
        let places = &setup.places;
        // The restored backup doesn't have this one any more, and the person knows that.
        setup.save("deleted", "old");
        let (mut store, keys) = open(places, "old", &setup.device);
        let id = store.list().last().unwrap().id;
        store.remove(id, &keys.items).unwrap();
        let contents = store.contents(&keys.items).unwrap();
        let chosen = backup::write(&places.backups, &setup.code.backup_key(), &contents).unwrap();
        let newer = setup.save("newer", "old");
        let new = "new".into();
        let restored = restore(places, &chosen, &setup.code, &new, COST, false).unwrap();
        assert_eq!(restored.other_backups.len(), 1);
        // A copy isn't one more, and one that came later is foreign.
        fs::copy(&newer, places.backups.join("copy")).unwrap();
        for number in 0..3 {
            let notices = setup.check("new");
            let paths = notices.with_more.into_iter().map(|it| it.path);
            assert_eq!(paths.collect::<Vec<_>>(), std::slice::from_ref(&newer));
            setup.save(&number.to_string(), "new");
        }
        // An edit of the person is no reason to name the backup that was restored.
        let (mut store, keys) = open(places, "new", &setup.device);
        let id = setup.contents.items[0].id;
        let Item::Login(mut bank) = login("bank") else {
            panic!("no login");
        };
        bank.username = "changed".into();
        (store.put(Some(id), &Item::Login(bank), &keys.items)).unwrap();
        assert_eq!(setup.check("new").with_more.len(), 1);
        let _ = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(setup.check("new").with_more.is_empty());
    }

    #[test]
    fn a_restore_names_the_backup_that_it_brings_back() {
        let setup = setup();
        let places = &setup.places;
        let newest = setup.save("two", "old");
        let key = setup.code.backup_key();
        let expected = backup::read(&newest, &key).unwrap().0;
        files::exchange_once_read(&newest, fs::read(&setup.backup).unwrap());
        let restored = restore(places, &newest, &setup.code, &"new".into(), COST, false).unwrap();
        assert_eq!(restored.backup, expected);
        assert_eq!(open(places, "new", &setup.device).0.list().len(), 2);
    }

    #[test]
    fn a_restored_item_was_not_changed_in_the_future() {
        let setup = setup();
        let places = &setup.places;
        let key = setup.code.backup_key();
        let mut contents = setup.contents.clone();
        contents.items[0].changed = u64::MAX;
        let chosen = backup::write(&places.backups, &key, &contents).unwrap();
        let _ = restore(places, &chosen, &setup.code, &"new".into(), COST, false).unwrap();
        assert!(open(places, "new", &setup.device).0.list()[0].changed <= now());
    }

    #[test]
    fn a_full_vault_can_be_restored_moved_and_get_a_new_code() {
        let _low = files::low_limits();
        let setup = setup();
        let places = &setup.places;
        let key = setup.code.backup_key();
        // Older ones, which a restored vault has to know.
        for number in 0..100 {
            let data = backup::encode(&key, &setup.contents, 1, &[number; 32]).unwrap();
            fs::write(places.backups.join(format!("older {number}")), data).unwrap();
        }
        let (mut store, keys) = open(places, "old", &setup.device);
        let large = |size: usize| {
            Entry::new(Item::Login(Login {
                note: "x".repeat(size).as_str().into(),
                ..Login::default()
            }))
        };
        store.add_all(&[large(1_000_000)], &keys.items).unwrap();
        // What is left is less than a restored vault needs for those older ones.
        let size = || fs::metadata(places.vault()).unwrap().len() as usize;
        let most = files::limit(store::MOST_SAVED);
        while size() + 1500 < most {
            let next = (most - size() - 1000).min(1_000_000);
            store.put(None, &large(next).item, &keys.items).unwrap();
        }
        let too_much = store.put(None, &large(1500).item, &keys.items);
        assert!(matches!(too_much, Err(Error::Refused(_))));
        let contents = store.contents(&keys.items).unwrap();
        let newest = backup::write(&places.backups, &key, &contents).unwrap();

        let file = places.folder.join("move");
        let code = crate::recovery::TransferCode::generate();
        transfer::write_sealed(&file, &contents, |salt| code.key(salt)).unwrap();
        let (moved, ..) = transfer::read_sealed(&file, |salt| code.key(salt)).unwrap();
        let (_other, there) = self::places();
        let device = device::create(&there.folder).unwrap();
        create(
            &there,
            &"old".into(),
            &device,
            COST,
            &RecoveryCode::generate(),
        )
        .unwrap();
        let (mut other, other_keys) = open(&there, "old", &device);
        other.add_all(&moved.items, &other_keys.items).unwrap();

        // An older vault that somebody put back has to know the older ones too.
        let mut newer = contents.clone();
        newer.items.push(Entry::new(login("two")));
        backup::add(&places.backups, &key, &newer).unwrap();
        let notices = check_backups(places, &mut store, &keys.items).unwrap();
        assert!(notices.no_new_backup.is_none() && notices.with_more.len() == 1);

        let _ = restore(places, &newest, &setup.code, &"new".into(), COST, false).unwrap();
        let (mut store, keys) = open(places, "new", &setup.device);
        assert_eq!(store.contents(&keys.items).unwrap().items, contents.items);
        assert!(size() > most);
        // The person can still change what is there.
        let first = &contents.items[0];
        let id = store.put(Some(first.id), &first.item, &keys.items);
        assert_eq!(id.unwrap(), first.id);
        let more = store.put(Some(first.id), &large(1000).item, &keys.items);
        assert!(matches!(more, Err(Error::Refused(_))));
        let unfinished = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(unfinished.0.is_none());
        setup.change_code("new", "newer", &RecoveryCode::generate());
        assert!(setup.check("newer").no_new_backup.is_none());
        let (mut store, keys) = open(places, "newer", &setup.device);
        store.remove(contents.items[0].id, &keys.items).unwrap();
    }

    /// Compares two times, because nobody knows how fast the computer is.
    #[test]
    fn four_times_the_items_do_not_take_sixteen_times_as_long() {
        let time = |count: usize| {
            let setup = setup();
            let places = &setup.places;
            let many = |what: &str| Contents {
                items: (0..count)
                    .map(|number| Entry::new(login(&format!("{what} {number}"))))
                    .collect(),
                ..setup.contents.clone()
            };
            let (mut there, remaining) = (many("one"), many("other"));
            let gone = Entry::new(login("gone"));
            there.items.push(gone.clone());
            let start = Instant::now();
            assert!(!has_more(&there, &there));
            assert!(has_more(&remaining, &there));
            let key = setup.code.backup_key();
            backup::write(&places.backups, &key, &there).unwrap();
            let goes = |it: &Contents| it.items.contains(&gone);
            let lost = last_copies(places, &key, &gone, &remaining, goes).unwrap();
            assert_eq!(lost.len(), count);
            start.elapsed()
        };
        // Something else may slow down one of them, but not each time.
        assert!((0..3).any(|_| time(10_000) < 8 * time(2_500)));
    }

    #[test]
    fn edits_after_a_restore_blame_no_backup() {
        let setup = setup();
        let places = &setup.places;
        // The second login is deleted by mistake, and comes back with the restored backup.
        let chosen = setup.save("two", "old");
        let key = setup.code.backup_key();
        let newer = backup::write(&places.backups, &key, &setup.contents).unwrap();
        let _ = restore(places, &chosen, &setup.code, &"new".into(), COST, false).unwrap();
        assert!(setup.check("new").with_more.is_empty());
        let (mut store, keys) = open(places, "new", &setup.device);
        let Item::Login(mut bank) = login("bank") else {
            panic!("no login");
        };
        bank.note = "made-up".into();
        let id = setup.contents.items[0].id;
        (store.put(Some(id), &Item::Login(bank), &keys.items)).unwrap();
        assert!(newer.exists() && setup.check("new").with_more.is_empty());
    }

    #[test]
    fn a_backup_of_an_earlier_code_is_named_until_it_is_confirmed() {
        let setup = setup();
        let kept = setup.save("two", "old");
        let copy = setup.places.folder.join("copy");
        fs::copy(&kept, &copy).unwrap();
        let code = RecoveryCode::generate();
        setup.change_code("old", "new", &code);
        let newest = backup::list(&setup.places.backups).unwrap()[0].path.clone();
        // It should be gone, but somebody put it back.
        let mut contents = backup::open(&copy, &setup.code).unwrap();
        contents.items.push(Entry::new(login("more")));
        let old_key = setup.code.backup_key();
        let back = backup::write(&setup.places.backups, &old_key, &contents).unwrap();
        let _ = restore(&setup.places, &newest, &code, &"x".into(), COST, false).unwrap();
        let named = setup.check("x").with_more;
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].path, back);
    }

    #[test]
    fn a_backup_of_another_computer_stays() {
        for new_code in [false, true] {
            let setup = setup();
            let foreign = another_computer(&setup).pop().unwrap();
            let password = if new_code { "new" } else { "old" };
            if new_code {
                setup.change_code("old", "new", &RecoveryCode::generate());
            }
            let foreign = setup.bring(&foreign);
            let files = || fs::read_dir(&setup.places.backups).unwrap().count();
            for number in 0..7 {
                let notices = setup.check(password);
                let mut named = [notices.foreign, notices.foreign_of_earlier_codes];
                assert_eq!(named[usize::from(new_code)], std::slice::from_ref(&foreign));
                named[usize::from(new_code)].clear();
                assert!(named.concat().is_empty() && notices.renamed.is_empty());
                assert!(notices.not_removed.is_none());
                // It may have the highest number, but the newest one of this vault is another one.
                let count = files();
                let _ = setup.check(password);
                assert_eq!(files(), count);
                let (mut store, keys) = open(&setup.places, password, &setup.device);
                let name = number.to_string();
                store.put(None, &login(&name), &keys.items).unwrap();
            }
            let _ = setup.check(password);
            // It doesn't take the place of another one.
            assert_eq!(files(), 5 + 1);
            assert!(foreign.exists());
        }
    }

    /// Whichever clock is ahead, and whatever was changed there.
    #[test]
    fn a_newer_password_of_another_computer_is_named() {
        for is_later in [false, true] {
            let setup = setup();
            let elsewhere = tempfile::tempdir().unwrap();
            let code = &setup.code;
            let other = Contents {
                history: History::begin(),
                ..backup::open(&setup.backup, code).unwrap()
            };
            let id = setup.contents.items[0].id;
            let key = setup.code.backup_key();
            let change = |of: &Contents, made, folder: &Path, change: fn(&mut Login)| {
                let mut contents = of.clone();
                let entry = (contents.items.iter_mut()).find(|it| it.id == id).unwrap();
                let Item::Login(login) = &mut entry.item else {
                    panic!("not a login");
                };
                change(login);
                entry.changed = made;
                contents.made = made;
                backup::write(folder, &key, &contents).unwrap()
            };
            let time = if is_later { now() + 200 } else { now() + 50 };
            let password = change(&other, time, elsewhere.path(), |login| {
                login.replace_password("the one in force".into());
            });
            let own = setup.save("two", "old");
            let own = backup::open(&own, code).unwrap();
            let note = change(&own, now() + 100, &setup.places.backups, |login| {
                login.note = "only a note".into();
            });
            let password = setup.bring(&password);
            let restored = restore(&setup.places, &note, code, &"x".into(), COST, false).unwrap();
            let named = restored.other_backups.into_iter().map(|it| it.path);
            assert_eq!(named.collect::<Vec<_>>(), [password]);
        }
    }

    #[test]
    fn a_folder_of_another_computer_can_be_restored() {
        let setup = setup();
        let all = another_computer(&setup);
        let own = setup.save("two", "old");
        let foreign: Vec<_> = all.iter().map(|path| setup.bring(path)).collect();
        let restore = |backup| {
            let (code, new) = (&setup.code, "new".into());
            restore(&setup.places, backup, code, &new, COST, false).unwrap()
        };
        let restored = restore(&foreign[2]);
        let named: Vec<_> = restored
            .other_backups
            .into_iter()
            .map(|it| it.path)
            .collect();
        assert_eq!(named, std::slice::from_ref(&own));
        // Said again, although it's older than the restored one.
        let named = setup.check("new").with_more;
        assert_eq!((named.len(), &named[0].path), (1, &own));
        assert!(named[0].number <= restored.backup.number);
        // The older ones of the other computer have nothing more. All belong to this vault now.
        assert_eq!(setup.check("new").foreign, [] as [PathBuf; 0]);
        for number in 0..6 {
            setup.save(&number.to_string(), "new");
        }
        assert!(own.exists() && foreign.iter().all(|path| path.exists()));

        let late = another_computer(&setup).pop().unwrap();
        let (mut store, keys) = open(&setup.places, "new", &setup.device);
        let _ = confirm_restore(&setup.places, &mut store, &keys.items).unwrap();
        // One more of that computer comes later.
        let late = setup.bring(&late);
        setup.save("last", "new");
        assert!(!own.exists() && !foreign.iter().any(|path| path.exists()));
        assert_eq!(setup.check("new").foreign, [late]);
        // The one that was restored counts too, also if it was somewhere else then.
        setup.bring(&all[2]);
        assert_eq!(setup.check("new").foreign.len(), 1);
    }

    #[test]
    fn a_backup_that_did_not_open_during_a_restore_stays() {
        let setup = setup();
        let foreign = setup.bring(&another_computer(&setup)[2]);
        let whole = fs::read(&foreign).unwrap();
        // It's still being copied.
        fs::write(&foreign, &whole[..whole.len() - 1]).unwrap();
        let (code, new) = (&setup.code, "new".into());
        restore(&setup.places, &setup.backup, code, &new, COST, false).unwrap();
        fs::write(&foreign, whole).unwrap();

        let (mut store, keys) = open(&setup.places, "new", &setup.device);
        let _ = confirm_restore(&setup.places, &mut store, &keys.items).unwrap();
        for number in 0..6 {
            setup.save(&number.to_string(), "new");
        }
        assert_eq!(setup.check("new").foreign, [foreign]);
    }

    fn in_the_way(path: &Path) -> Deletion {
        Deletion::InForeignBackups(vec![path.to_owned()])
    }

    #[test]
    fn foreign_backups_stop_a_deletion_for_good() {
        let setup = setup();
        let places = &setup.places;
        let shared = setup.contents.items[0].id;
        let (mut store, keys) = open(places, "old", &setup.device);
        let own = store.put(None, &login("two"), &keys.items).unwrap();
        let foreign = setup.bring(&another_computer(&setup)[0]);
        let mut delete = |id| delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        // It can't have this one.
        assert_eq!(delete(own), Deletion::Done);

        let state = || {
            let backups = backup::list(&places.backups).unwrap();
            (fs::read(places.vault()).unwrap(), backups)
        };
        let before = state();
        assert_eq!(delete(shared), in_the_way(&foreign));
        assert!(state() == before);
        // Damaged in the contents, and in the part that says whose it is.
        let whole = fs::read(&foreign).unwrap();
        for place in [whole.len() / 2, 80] {
            let mut damaged = whole.clone();
            damaged[place] ^= 1;
            fs::write(&foreign, damaged).unwrap();
            assert_eq!(setup.check("old").foreign, std::slice::from_ref(&foreign));
            assert_eq!(delete(shared), in_the_way(&foreign));
            assert!(state() == before);
        }
        fs::remove_file(foreign).unwrap();
        assert_eq!(delete(shared), Deletion::Done);
        assert!(open(places, "old", &setup.device).0.list().is_empty());
    }

    #[test]
    fn backups_with_a_damaged_start_stop_a_deletion_for_good() {
        let setup = setup();
        let places = &setup.places;
        let whole = fs::read(&setup.backup).unwrap();
        setup.save("another", "old");
        let (mut store, keys) = open(places, "old", &setup.device);
        let id = setup.contents.items[0].id;
        let mut delete = || delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        // More than the mark, the version, the salt and the key check.
        for place in 0..90 {
            let mut damaged = whole.clone();
            damaged[place] ^= 1;
            fs::write(&setup.backup, damaged).unwrap();
            assert_eq!(delete(), in_the_way(&setup.backup), "byte {place}");
        }
        for size in [0, 8, 50] {
            fs::write(&setup.backup, &whole[..size]).unwrap();
            assert_eq!(delete(), in_the_way(&setup.backup), "{size} bytes");
        }
        // Under another name, the mark still tells.
        fs::remove_file(&setup.backup).unwrap();
        let renamed = places.backups.join("renamed");
        fs::write(&renamed, &whole[..50]).unwrap();
        assert_eq!(delete(), in_the_way(&renamed));
        fs::remove_file(renamed).unwrap();
        // Nothing of ours, or whole and of a code that the vault doesn't know.
        fs::write(places.backups.join("notes.txt"), "made-up").unwrap();
        let other_key = RecoveryCode::generate().backup_key();
        backup::write(&places.backups, &other_key, &setup.contents).unwrap();
        assert_eq!(delete(), Deletion::Done);
    }

    #[cfg(unix)]
    #[test]
    fn links_to_backups_are_named_like_files_that_can_not_be_read() {
        let setup = setup();
        let places = &setup.places;
        let elsewhere = places.folder.join("moved");
        setup.save("another", "old");
        fs::rename(&setup.backup, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &setup.backup).unwrap();
        std::os::unix::fs::symlink(&elsewhere, places.backups.join("notes")).unwrap();
        let (mut store, keys) = open(places, "old", &setup.device);
        let id = setup.contents.items[0].id;
        let result = delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        assert_eq!(result, in_the_way(&setup.backup));

        let (old, new, code) = ("old".into(), "new".into(), RecoveryCode::generate());
        let (_, unfinished) =
            change_password(places, &old, &new, &setup.device, COST, Some(&code), false).unwrap();
        assert!(unfinished.0.is_some());
        let notices = setup.check("new");
        assert_eq!(notices.unreadable, std::slice::from_ref(&setup.backup));
        assert!(notices.not_removed.is_none());
    }

    #[test]
    fn a_new_code_names_backups_with_a_damaged_start() {
        for place in [0, 8, 20, 50] {
            let setup = setup();
            let mut damaged = fs::read(&setup.backup).unwrap();
            damaged[place] ^= 1;
            fs::write(&setup.backup, damaged).unwrap();
            let (old, new, code) = ("old".into(), "new".into(), RecoveryCode::generate());
            let device = &setup.device;
            let _ = setup.check("old");
            let changed =
                change_password(&setup.places, &old, &new, device, COST, Some(&code), false);
            // Damage in the salt or the key check looks like another code.
            let looks_unknown = place > 8;
            assert_eq!(
                changed.unwrap().1.0.is_none(),
                looks_unknown,
                "byte {place}"
            );
            let mut notices = setup.check("new");
            if looks_unknown {
                std::mem::swap(&mut notices.unreadable, &mut notices.of_unknown_codes);
            }
            assert_eq!(notices.unreadable, [setup.backup], "byte {place}");
            assert!(notices.not_removed.is_none() && notices.of_unknown_codes.is_empty());
        }
    }

    #[test]
    fn a_foreign_backup_of_an_earlier_code_stops_a_deletion_for_good() {
        let setup = setup();
        let places = &setup.places;
        let foreign = another_computer(&setup).pop().unwrap();
        setup.change_code("old", "new", &RecoveryCode::generate());
        let foreign = setup.bring(&foreign);
        let (mut store, keys) = open(places, "new", &setup.device);
        let id = setup.contents.items[0].id;
        let mut delete = || delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        assert_eq!(delete(), in_the_way(&foreign));
        fs::remove_file(foreign).unwrap();
        assert_eq!(delete(), Deletion::Done);
    }

    #[test]
    fn a_second_restore_still_says_what_is_missing() {
        let setup = setup();
        let places = &setup.places;
        let newer = setup.save("two", "old");
        let restore = |backup: &Path| {
            let restored = restore(places, backup, &setup.code, &"new".into(), COST, false);
            let others = restored.unwrap().other_backups.into_iter();
            others.map(|it| it.path).collect::<Vec<_>>()
        };
        assert_eq!(restore(&setup.backup), std::slice::from_ref(&newer));
        let latest = setup.save("three", "new");
        assert_eq!(restore(&latest), [newer]);
    }

    #[test]
    fn only_what_was_confirmed_is_not_named_again() {
        let setup = setup();
        let places = &setup.places;
        let key = setup.code.backup_key();
        // The person has deleted something, which the backup of the day before still has.
        let with_more = setup.save("two", "old");
        let mut contents = backup::open_with_key(&with_more, &key).unwrap();
        fs::remove_file(with_more).unwrap();
        contents.made -= 24 * 60 * 60;
        let older = backup::write(&places.backups, &key, &contents).unwrap();
        contents.items.pop();
        contents.made = now();
        backup::write(&places.backups, &key, &contents).unwrap();
        let late = another_computer(&setup).remove(0);
        let restore_newest = || {
            let newest = backup::list(&places.backups).unwrap().remove(0).path;
            let new = "new".into();
            let restored = restore(places, &newest, &setup.code, &new, COST, false).unwrap();
            let _ = setup.check("new");
            let others = restored.other_backups.into_iter();
            others.map(|it| it.path).collect::<Vec<_>>()
        };
        assert_eq!(restore_newest(), [] as [PathBuf; 0]);
        setup.save("three", "new");
        assert_eq!(restore_newest(), std::slice::from_ref(&older));
        setup.save("four", "new");
        let (mut store, keys) = open(places, "new", &setup.device);
        let _ = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(older.exists());
        assert_eq!(restore_newest(), [] as [PathBuf; 0]);

        let (mut store, keys) = open(places, "new", &setup.device);
        let _ = confirm_restore(places, &mut store, &keys.items).unwrap();
        // Nobody has confirmed anything about this one.
        let late = setup.bring(&late);
        assert_eq!(restore_newest(), [late]);
    }

    #[test]
    fn everything_that_a_restored_login_lacks_counts() {
        let login = Login {
            name: "bank".into(),
            username: "someone".into(),
            password: "in force".into(),
            note: "a note".into(),
            ..Login::default()
        };
        let lacks_with = |change: fn(&mut Login)| {
            let mut other = login.clone();
            change(&mut other);
            lacks(&Item::Login(login.clone()), &Item::Login(other))
        };
        let changes: [fn(&mut Login); 4] = [
            |it| it.password = "another".into(),
            |it| it.username = "somebody".into(),
            |it| it.note = "another note".into(),
            |it| {
                it.addresses.push(Address {
                    url: "https://example.com".into(),
                    matching: Matching::WholeSite,
                });
            },
        ];
        for (number, change) in changes.into_iter().enumerate() {
            assert!(lacks_with(change), "change {number}");
        }
        assert!(!lacks_with(|it| it.name = "my bank".into()));
        // The one that was restored has replaced the other password.
        let mut later = login.clone();
        later.replace_password("later".into());
        let (later, login) = (Item::Login(later), Item::Login(login));
        assert!(!lacks(&later, &login) && lacks(&login, &later));

        let passkey = |private_key: &[u8]| {
            Item::Passkey(Passkey {
                rp_id: "example.com".into(),
                rp_name: String::new(),
                user_handle: Vec::new(),
                user_name: String::new(),
                user_display_name: String::new(),
                credential_id: Vec::new(),
                algorithm: Algorithm::MlDsa44,
                private_key: private_key.into(),
            })
        };
        assert!(lacks(&passkey(b"one"), &passkey(b"two")));
        assert!(!lacks(&passkey(b"one"), &passkey(b"one")));
        assert!(lacks(&passkey(b"one"), &login));
    }

    #[test]
    fn names_do_not_decide_what_is_newer() {
        let newest_time = format!(
            "backup-{:012}-{:012}-00000000.rbvault",
            now() + 9,
            now() + 9
        );
        for name in [
            &newest_time,
            "backup-999999999999-999999999999-00000000.rbvault",
        ] {
            let setup = setup();
            let places = &setup.places;
            let newer = ["two", "three"].map(|name| setup.save(name, "old"));
            let copy = places.backups.join(name);
            fs::copy(&setup.backup, &copy).unwrap();
            // The newest one gets an old name.
            let hidden = places
                .backups
                .join("backup-000000000001-000000000001-00000000.rbvault");
            fs::rename(&newer[1], &hidden).unwrap();
            // Two names for the same one are still one.
            fs::copy(&hidden, places.backups.join("again.rbvault")).unwrap();

            let new = "new".into();
            let restored = restore(places, &copy, &setup.code, &new, COST, false).unwrap();
            assert!(restored.backup.is_renamed);
            assert_eq!(restored.backup.made, setup.contents.made);
            let found: Vec<_> = restored.other_backups.iter().map(|it| &it.path).collect();
            assert_eq!(found.len(), 2);
            assert_eq!(found[1], &newer[0]);
            for number in 0..10 {
                setup.save(&number.to_string(), "new");
            }
            assert!(found.iter().all(|path| path.exists()) && copy.exists());

            let notices = setup.check("new");
            let mut renamed: Vec<_> = notices.renamed.iter().map(|it| &it.path).collect();
            renamed.sort();
            let mut expected = [&copy, &hidden, &places.backups.join("again.rbvault")];
            expected.sort();
            assert_eq!(renamed, expected);
        }
    }

    #[test]
    fn other_files_do_not_stop_backups() {
        let setup = setup();
        let places = &setup.places;
        let last = |digit| format!("backup-999999999999-999999999999-0000000{digit}.rbvault");
        fs::write(places.backups.join(last(1)), "").unwrap();
        fs::write(places.backups.join(last(2)), "RBBACKUP\x01 damaged").unwrap();
        let other = RecoveryCode::generate().backup_key();
        let foreign = backup::write(&places.backups, &other, &setup.contents).unwrap();
        fs::rename(foreign, places.backups.join(last(3))).unwrap();
        let mut whole = fs::read(&setup.backup).unwrap();
        whole.truncate(whole.len() / 2);
        fs::write(places.backups.join(last(4)), whole).unwrap();

        for number in 0..7 {
            let path = setup.save(&number.to_string(), "old");
            assert!(backup::open(&path, &setup.code).is_ok());
        }
        let _ = setup.check("old");
        assert!((1..5).all(|digit| places.backups.join(last(digit)).exists()));
        let own = || {
            backup::look(&places.backups, &setup.code.backup_key(), &[])
                .unwrap()
                .own
        };
        let right = own().into_iter().filter(|backup| !backup.is_renamed);
        assert_eq!(right.count(), 5);
        let (old, new, code) = ("old".into(), "new".into(), RecoveryCode::generate());
        let (_, unfinished) =
            change_password(places, &old, &new, &setup.device, COST, Some(&code), false).unwrap();
        assert!(unfinished.0.is_some() && own().is_empty());
        // The third one is whole, and the fourth was ours.
        let mut named = setup.check("new").unreadable;
        named.sort();
        assert_eq!(named, [1, 2].map(|digit| places.backups.join(last(digit))));
        assert!((1..4).all(|digit| places.backups.join(last(digit)).exists()));
    }

    #[test]
    fn newer_backups_of_an_unknown_code_are_reported() {
        let setup = setup();
        let places = &setup.places;
        let old_vault = fs::read(places.vault()).unwrap();
        let old_backup = places.folder.join("copy");
        fs::copy(&setup.backup, &old_backup).unwrap();
        // Someone else's from before is no news.
        let other = RecoveryCode::generate().backup_key();
        let long_ago = Contents {
            made: 5,
            ..Contents::default()
        };
        let long_ago = backup::write(&places.backups, &other, &long_ago).unwrap();
        let nothing = format!("{:?}", Notices::default());
        assert_eq!(format!("{:?}", setup.check("old")), nothing);

        let new = RecoveryCode::generate();
        setup.change_code("old", "new", &new);
        assert_eq!(format!("{:?}", setup.check("new")), nothing);
        let newest = backup::list(&places.backups).unwrap().remove(0).path;

        // The complete older file needs the older password.
        fs::write(places.vault(), &old_vault).unwrap();
        let unlock = |password: &str| {
            store::unlock(&places.vault(), &password.into(), &setup.device.key).is_ok()
        };
        assert!(!unlock("new") && unlock("old"));
        // Said each time, also when the vault has made newer backups.
        for _ in 0..2 {
            assert_eq!(
                setup.check("old").of_unknown_codes,
                std::slice::from_ref(&newest)
            );
        }

        let restore = |backup: &Path, code: &RecoveryCode| {
            restore(places, backup, code, &"x".into(), COST, false).unwrap()
        };
        let mut found = restore(&old_backup, &setup.code).of_unknown_codes;
        found.sort();
        assert_eq!(found, [long_ago.clone(), newest.clone()]);
        // The new code knows the old one.
        assert_eq!(restore(&newest, &new).of_unknown_codes, [long_ago]);
    }

    #[test]
    fn a_file_in_place_of_the_folder_for_restoring_stops_nothing() {
        let setup = setup();
        let places = &setup.places;
        let in_the_way = places.folder.join(RESTORED);
        fs::write(&in_the_way, "").unwrap();
        setup.restore(false).unwrap();
        assert!(!in_the_way.exists());

        fs::write(&in_the_way, "").unwrap();
        let (mut store, keys) = open(places, "new", &setup.device);
        let unfinished = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(unfinished.0.is_none() && !in_the_way.exists());
    }

    /// An administrator can remove everything, so this only tests something for others.
    #[cfg(unix)]
    #[test]
    fn a_link_that_can_not_be_removed_is_not_followed() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let (_folder, places) = places();
        let elsewhere = tempfile::tempdir().unwrap();
        let photo = elsewhere.path().join("photo");
        fs::write(&photo, "").unwrap();
        let link = places.folder.join(RESTORED);
        symlink(elsewhere.path(), &link).unwrap();
        fs::set_permissions(&places.folder, PermissionsExt::from_mode(0o500)).unwrap();
        let result = remove_left_over(&link);
        fs::set_permissions(&places.folder, PermissionsExt::from_mode(0o700)).unwrap();
        assert!(photo.exists() && result.is_err() == link.is_symlink());
    }

    /// An administrator can remove everything, so this only tests something for others.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_can_not_be_emptied_stops_nothing() {
        use std::os::unix::fs::PermissionsExt;

        let set_mode =
            |path: &Path, mode| fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
        let setup = setup();
        let places = &setup.places;
        let left_over = places.folder.join(RESTORED);
        fs::create_dir_all(left_over.join("other/inside")).unwrap();
        fs::write(left_over.join("vault"), "").unwrap();
        set_mode(&left_over.join("other"), 0o500);
        if fs::remove_dir(left_over.join("other/inside")).is_ok() {
            return;
        }
        let (mut store, keys) = open(places, "old", &setup.device);
        let own = store.put(None, &login("two"), &keys.items).unwrap();
        let mut delete = |id| delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        assert_eq!(delete(own), Deletion::Done);
        assert!(left_over.exists() && !left_over.join("vault").exists());

        // If the vault itself can't be removed, it may have the item.
        fs::write(left_over.join("vault"), "").unwrap();
        set_mode(&left_over, 0o500);
        let id = setup.contents.items[0].id;
        assert_eq!(delete(id), in_the_way(&left_over));

        // A restore doesn't need this name, but the folder is still named then.
        setup.restore(false).unwrap();
        assert!(!left_over.exists());
        let [aside] = &left_overs(places).unwrap()[..] else {
            panic!("no folder");
        };
        let (mut store, keys) = open(places, "new", &setup.device);
        let unfinished = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(unfinished.0.is_some());
        let mut delete = || delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        assert_eq!(delete(), in_the_way(aside));
        set_mode(aside, 0o700);
        assert_eq!(delete(), Deletion::Done);
        set_mode(&aside.join("other"), 0o700);
    }

    #[test]
    fn only_a_vault_that_was_set_aside_has_to_be_confirmed() {
        let setup = setup();
        let places = &setup.places;
        fs::create_dir(
            places
                .folder
                .join("vault.old-000000000001-0000000000000001"),
        )
        .unwrap();
        let (store, _) = open(places, "old", &setup.device);
        assert!(is_confirmed(places, &store).unwrap());
    }

    #[test]
    fn backups_with_a_bad_sector_stop_a_deletion_for_good() {
        let setup = setup();
        let places = &setup.places;
        let own = places.backups.join("own").with_extension(files::BAD_SECTOR);
        fs::copy(&setup.backup, &own).unwrap();
        let (mut store, keys) = open(places, "old", &setup.device);
        let id = setup.contents.items[0].id;
        let mut delete = || delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        assert_eq!(delete(), in_the_way(&own));
        fs::remove_file(own).unwrap();
        let foreign = &another_computer(&setup)[0];
        let other = places
            .backups
            .join("other")
            .with_extension(files::BAD_SECTOR);
        fs::copy(foreign, &other).unwrap();
        assert_eq!(delete(), in_the_way(&other));
        assert!(setup.backup.exists());
        fs::remove_file(other).unwrap();
        assert_eq!(delete(), Deletion::Done);
    }

    #[test]
    fn a_backup_with_more_than_an_older_vault_file_is_named_until_the_person_is_sure() {
        let setup = setup();
        let places = &setup.places;
        // Only what came after the older file is missing in it.
        setup.save("deleted", "old");
        let (mut store, keys) = open(places, "old", &setup.device);
        store.remove(store.list()[1].id, &keys.items).unwrap();
        let contents = store.contents(&keys.items).unwrap();
        backup::write(&places.backups, &setup.code.backup_key(), &contents).unwrap();
        let older = fs::read(places.vault()).unwrap();
        let newer = setup.save("two", "old");
        assert!(setup.check("old").with_more.is_empty());
        fs::write(places.vault(), older).unwrap();
        // Also if the vault ends right after the first time.
        for _ in 0..2 {
            let named = setup.check("old").with_more;
            let named: Vec<_> = named.iter().map(|it| &it.path).collect();
            assert_eq!(named, [&newer]);
        }
        let (mut store, keys) = open(places, "old", &setup.device);
        assert!(!is_confirmed(places, &store).unwrap());
        // Whatever happens to the newer backups in the meantime.
        for backup in backup::list(&places.backups).unwrap() {
            if backup.path != newer {
                fs::remove_file(backup.path).unwrap();
            }
        }
        let _ = confirm_restore(places, &mut store, &keys.items).unwrap();
        let _ = setup.check("old");
        let (mut store, keys) = open(places, "old", &setup.device);
        let id = setup.contents.items[0].id;
        let result = delete_for_good(places, &mut store, &keys.items, id, true).unwrap();
        assert_eq!(result, Deletion::Done);
    }

    #[test]
    fn a_newer_backup_is_named_even_if_the_one_of_the_older_vault_is_gone() {
        let setup = setup();
        let places = &setup.places;
        let older = fs::read(places.vault()).unwrap();
        let newer = setup.save("two", "old");
        fs::write(places.vault(), older).unwrap();
        fs::remove_file(&setup.backup).unwrap();
        let named = setup.check("old").with_more;
        assert!(named.len() == 1 && named[0].path == newer);
    }

    #[test]
    fn a_newer_backup_is_named_even_if_the_disk_was_full_at_first() {
        let setup = setup();
        let places = &setup.places;
        let older = fs::read(places.vault()).unwrap();
        let newer = setup.save("two", "old");
        fs::write(places.vault(), older).unwrap();
        let (mut store, keys) = open(places, "old", &setup.device);
        let full = files::full_disk();
        let notices = check_backups(places, &mut store, &keys.items).unwrap();
        assert!(notices.no_new_backup.is_some() && !is_confirmed(places, &store).unwrap());
        drop(full);
        store.put(None, &login("three"), &keys.items).unwrap();
        let contents = store.contents(&keys.items).unwrap();
        backup::write(&places.backups, &setup.code.backup_key(), &contents).unwrap();
        let named = setup.check("old").with_more;
        assert!(named.len() == 1 && named[0].path == newer);
    }

    /// Deleted while there could be no backup, such as on a full disk.
    #[test]
    fn a_confirmation_counts_even_if_the_last_change_has_no_backup() {
        let setup = setup();
        let places = &setup.places;
        setup.save("two", "old");
        setup.restore(false).unwrap();
        let _ = setup.check("new");
        setup.save("three", "new");
        let (mut store, keys) = open(places, "new", &setup.device);
        store.remove(store.list()[1].id, &keys.items).unwrap();
        let _ = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(is_confirmed(places, &store).unwrap());
    }

    /// Such as after somebody put back all files from a copy of the whole computer.
    #[test]
    fn an_older_vault_still_knows_its_backups_of_earlier_codes() {
        let mut setup = setup();
        let elsewhere = setup.places.folder.join(setup.backup.file_name().unwrap());
        fs::copy(&setup.backup, &elsewhere).unwrap();
        let code = RecoveryCode::generate();
        setup.change_code("old", "new", &code);
        setup.code = code;
        let older = fs::read(setup.places.vault()).unwrap();
        setup.save("two", "new");
        fs::write(setup.places.vault(), older).unwrap();
        let earlier = setup.bring(&elsewhere);
        let notices = setup.check("new");
        assert!(notices.foreign_of_earlier_codes.is_empty() && earlier.exists());
        let (mut store, keys) = open(&setup.places, "new", &setup.device);
        let _ = confirm_restore(&setup.places, &mut store, &keys.items).unwrap();
        assert!(!earlier.exists());
    }

    #[test]
    fn nothing_is_deleted_for_good_while_the_backups_are_elsewhere() {
        let setup = setup();
        let places = &setup.places;
        let id = setup.contents.items[0].id;
        let elsewhere = places.folder.join("elsewhere");
        fs::rename(&places.backups, &elsewhere).unwrap();
        let (mut store, keys) = open(places, "old", &setup.device);
        let result = delete_for_good(places, &mut store, &keys.items, id, true);
        assert!(matches!(result, Err(Error::Refused(NO_BACKUP))));
        assert_eq!(store.list().len(), 1);
        // They are back.
        fs::rename(&elsewhere, &places.backups).unwrap();
        let result = delete_for_good(places, &mut store, &keys.items, id, true);
        assert!(result.unwrap() == Deletion::Done && !setup.backup.exists());
    }

    /// Anybody can put as many there as they like, as large as they like.
    #[test]
    fn an_unlock_reads_only_the_start_of_backups_of_unknown_codes() {
        let setup = setup();
        let places = &setup.places;
        setup.change_code("old", "new", &RecoveryCode::generate());
        let other = RecoveryCode::generate().backup_key();
        let foreign = backup::write(&places.backups, &other, &setup.contents).unwrap();
        let unread = foreign.with_extension(files::BAD_SECTOR);
        fs::rename(foreign, &unread).unwrap();
        let notices = setup.check("new");
        assert_eq!(notices.of_unknown_codes, [unread]);
        assert!(notices.unreadable.is_empty());
    }

    #[test]
    fn a_failed_backup_hides_no_warnings() {
        let setup = setup();
        let places = &setup.places;
        let old_vault = fs::read(places.vault()).unwrap();
        setup.change_code("old", "new", &RecoveryCode::generate());
        let newest = backup::list(&places.backups).unwrap().remove(0).path;
        fs::write(places.vault(), &old_vault).unwrap();
        let _full = files::full_disk();
        let notices = setup.check("old");
        assert!(matches!(notices.no_new_backup, Some(Error::Io(_))));
        assert_eq!(notices.of_unknown_codes, [newest]);
        assert!(notices.finished().is_err());
    }

    /// Those of an earlier code may be all that is left.
    #[test]
    fn a_failed_backup_leaves_those_of_earlier_codes() {
        let setup = setup();
        let places = &setup.places;
        let code = RecoveryCode::generate();
        let [old, new] = ["old", "new"].map(SecretString::from);
        let (device, key) = (&setup.device.key, code.backup_key());
        store::change_password(
            &places.vault(),
            &store::read(&places.vault()).unwrap(),
            &old,
            &new,
            device,
            COST,
            Some(&key),
        )
        .unwrap();
        let full = files::full_disk();
        assert!(setup.check("new").no_new_backup.is_some() && setup.backup.exists());
        drop(full);
        assert!(setup.check("new").no_new_backup.is_none() && !setup.backup.exists());
    }

    /// A broken device secret, but no vault that could be set aside.
    #[test]
    fn only_a_restore_has_to_be_confirmed() {
        let setup = setup();
        let places = &setup.places;
        let secret = places.folder.join(device::FILE_NAME);
        let elsewhere = places.folder.join("copy");
        fs::rename(&setup.backup, &elsewhere).unwrap();
        let is_confirmed = |password: &str, device: &DeviceSecret| {
            is_confirmed(places, &open(places, password, device).0).unwrap()
        };
        fs::remove_file(places.vault()).unwrap();
        fs::write(&secret, "broken").unwrap();
        let device = device::create(&places.folder).unwrap();
        create(places, &"old".into(), &device, COST, &setup.code).unwrap();
        assert!(files::has_old(&secret).unwrap() && is_confirmed("old", &device));

        fs::remove_file(places.vault()).unwrap();
        fs::write(&secret, "broken").unwrap();
        let new = "new".into();
        let restored = restore(places, &elsewhere, &setup.code, &new, COST, true).unwrap();
        assert!(!is_confirmed("new", &restored.device));
        let (mut store, keys) = open(places, "new", &restored.device);
        let _ = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(is_confirmed("new", &restored.device) && !files::has_old(&secret).unwrap());
    }

    #[test]
    fn the_cost_is_at_least_the_minimum() {
        let (cost, least) = (cost_for_this_computer().unwrap(), PasswordCost::MINIMUM);
        assert_eq!(
            (cost.memory_kib, cost.lanes),
            (least.memory_kib, least.lanes)
        );
        assert!((least.passes..=24).contains(&cost.passes));
    }

    #[test]
    fn what_cannot_be_removed_hides_no_warnings() {
        let setup = setup();
        let places = &setup.places;
        let old_vault = fs::read(places.vault()).unwrap();
        setup.change_code("old", "new", &RecoveryCode::generate());
        let newest = backup::list(&places.backups).unwrap().remove(0).path;
        fs::write(places.vault(), &old_vault).unwrap();
        let (mut store, keys) = open(places, "old", &setup.device);
        store.confirm_restore(&keys.items).unwrap();
        let broken = files::no_folder_sync();
        let notices = setup.check("old");
        assert!(notices.not_removed.is_some());
        assert_eq!(notices.of_unknown_codes, std::slice::from_ref(&newest));
        // So that the next unlock tries again.
        assert!(open(places, "old", &setup.device).0.old_vaults_must_go());
        drop(broken);
        let notices = setup.check("old");
        assert!(notices.not_removed.is_none());
        assert_eq!(notices.of_unknown_codes, [newest]);
        assert!(!open(places, "old", &setup.device).0.old_vaults_must_go());
    }

    /// An administrator can read everything, so this only tests something for others.
    #[cfg(unix)]
    #[test]
    fn unreadable_backups_do_not_stop_the_check() {
        use std::os::unix::fs::PermissionsExt;

        let setup = setup();
        let places = &setup.places;
        setup.save("later", "old");
        fs::set_permissions(&setup.backup, PermissionsExt::from_mode(0o000)).unwrap();
        if File::open(&setup.backup).is_ok() {
            return;
        }
        assert!(setup.check("old").not_removed.is_none());
        // With an earlier code, nobody can tell whether this one should be gone.
        let [old, new] = ["old", "new"].map(SecretString::from);
        let code = RecoveryCode::generate();
        let (_, unfinished) =
            change_password(places, &old, &new, &setup.device, COST, Some(&code), false).unwrap();
        assert!(unfinished.0.is_some());
        let notices = setup.check("new");
        assert!(notices.not_removed.is_some());
        assert_eq!(notices.unreadable, std::slice::from_ref(&setup.backup));
    }

    /// An administrator can read everything, so this only tests something for others.
    #[cfg(unix)]
    #[test]
    fn unreadable_files_stop_a_deletion_for_good() {
        use std::os::unix::fs::PermissionsExt;

        let setup = setup();
        let places = &setup.places;
        let notes = places.backups.join("notes.txt");
        fs::write(&notes, "").unwrap();
        fs::set_permissions(&notes, PermissionsExt::from_mode(0o000)).unwrap();
        if File::open(&notes).is_ok() {
            return;
        }
        let (mut store, keys) = open(places, "old", &setup.device);
        let id = setup.contents.items[0].id;
        let mut delete = || delete_for_good(places, &mut store, &keys.items, id, false).unwrap();
        assert_eq!(delete(), in_the_way(&notes));
        assert!(setup.backup.exists());
        fs::remove_file(notes).unwrap();
        assert!(delete() == Deletion::Done && !setup.backup.exists());
    }

    /// An administrator can read everything, so this only tests something for others.
    #[cfg(unix)]
    #[test]
    fn unreadable_backups_stay_after_a_restore() {
        use std::os::unix::fs::PermissionsExt;

        let setup = setup();
        let places = &setup.places;
        let elsewhere = places.folder.join("copy");
        fs::copy(&setup.backup, &elsewhere).unwrap();
        fs::set_permissions(&setup.backup, PermissionsExt::from_mode(0o000)).unwrap();
        if File::open(&setup.backup).is_ok() {
            return;
        }
        restore(places, &elsewhere, &setup.code, &"new".into(), COST, false).unwrap();
        fs::set_permissions(&setup.backup, PermissionsExt::from_mode(0o600)).unwrap();
        for number in 0..10 {
            setup.save(&number.to_string(), "new");
        }
        assert!(setup.backup.exists());
    }

    #[test]
    fn sign_ins_of_an_older_password_do_not_come_back() {
        let setup = setup();
        let (places, device) = (&setup.places, &setup.device.key);
        let (_, keys) = open(places, "old", &setup.device);
        let site = "https://example.com";
        let mut all = open_sign_ins(places, &keys.sign_ins, device).unwrap();
        all.put(site, b"cookie", &keys.sign_ins).unwrap();
        let before = fs::read(places.sign_ins()).unwrap();
        setup.change_code("old", "new", &RecoveryCode::generate());
        // Also after a crash just before they were encrypted again, or while they were saved.
        let new = places.folder.join("sign-ins.new");
        fs::write(places.sign_ins(), &before).unwrap();
        fs::write(&new, &before).unwrap();
        let (_, keys) = open(places, "new", &setup.device);
        let result = open_sign_ins(places, &keys.sign_ins, device);
        assert!(matches!(result, Err(Error::WrongKey)));
        // They stay for the person to decide, but not in a second file that nobody would hear of.
        assert!(places.sign_ins().exists() && !new.exists());
        remove_sign_ins(places).unwrap();
        let all = open_sign_ins(places, &keys.sign_ins, device).unwrap();
        assert!(all.get(site, &keys.sign_ins).unwrap().is_none());
        assert!(!places.sign_ins().exists());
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
        store::change_password(
            &places.vault(),
            &store::read(&places.vault()).unwrap(),
            &old,
            &new,
            device,
            COST,
            Some(&key),
        )
        .unwrap();
        assert_eq!(setup.old_files().len(), 1);

        let (mut store, keys) = open(places, "newer", &setup.device);
        assert!(store.old_vaults_must_go());
        let _ = check_backups(places, &mut store, &keys.items).unwrap();
        assert_eq!(setup.old_files().len(), 0);
        let (store, _) = open(places, "newer", &setup.device);
        assert!(!store.old_vaults_must_go());
    }

    #[test]
    fn a_leaked_password_leaves_no_old_device_secret() {
        let setup = setup();
        let places = &setup.places;
        let secret = places.folder.join(device::FILE_NAME);
        fs::write(&secret, "broken").unwrap();
        let device = setup.restore(true).unwrap();
        assert!(files::has_old(&secret).unwrap());
        let [old, new] = ["new", "newer"].map(SecretString::from);
        let code = RecoveryCode::generate();
        let (_, unfinished) =
            change_password(places, &old, &new, &device, COST, Some(&code), true).unwrap();
        assert!(unfinished.0.is_none() && !files::has_old(&secret).unwrap());
        open(places, "newer", &device);
    }

    #[test]
    fn restored_vaults_know_the_replaced_codes() {
        let setup = setup();
        let places = &setup.places;
        let new = RecoveryCode::generate();
        setup.change_code("old", "newer", &new);
        let (store, keys) = open(places, "newer", &setup.device);
        // Such as those that couldn't be deleted then.
        let left_overs = ["one", "two"].map(|name| setup.save(name, "newer"));
        // The clock says that the restored one is newer. That proves nothing about what is in it.
        let mut contents = store.contents(&keys.items).unwrap();
        contents.made += 10;
        let backup = backup::write(&places.backups, &new.backup_key(), &contents).unwrap();
        let password = "new".into();
        let restored = restore(places, &backup, &new, &password, COST, false).unwrap();
        assert!(restored.of_unknown_codes.is_empty());
        let (mut store, keys) = open(places, "new", &setup.device);
        let replaced = store.replaced_backup_keys(&keys.items).unwrap();
        assert_eq!(replaced, [setup.code.backup_key()]);
        // They have something that the restored one doesn't, so the person decides.
        assert_eq!(restored.other_backups.len(), 2);
        let _ = check_backups(places, &mut store, &keys.items).unwrap();
        assert!(left_overs.iter().all(|path| path.exists()) && backup.exists());
        let finished = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(finished.0.is_none());
        assert!(!left_overs.iter().any(|path| path.exists()) && backup.exists());
    }

    #[test]
    fn restoring_from_another_computer_loses_nothing() {
        let setup = setup();
        let places = &setup.places;
        // Another computer gets the same vault, and then a new code.
        let (_folder, others) = tests::places();
        let old: SecretString = "old".into();
        let restored = restore(&others, &setup.backup, &setup.code, &old, COST, false).unwrap();
        let new_code = RecoveryCode::generate();
        let (_, unfinished) = change_password(
            &others,
            &old,
            &"newer".into(),
            &restored.device,
            COST,
            Some(&new_code),
            true,
        )
        .unwrap();
        assert!(unfinished.0.is_none());
        // This one goes on with the old code, and then gets the backup of the other one.
        let later = setup.save("only here", "old");
        let theirs = backup::list(&others.backups).unwrap().remove(0).path;
        let restored = restore(places, &theirs, &new_code, &"new".into(), COST, false).unwrap();
        let newer: Vec<_> = (restored.other_backups.iter()).map(|it| &it.path).collect();
        assert_eq!(newer, [&later]);
        let (mut store, keys) = open(places, "new", &setup.device);
        for _ in 0..2 {
            let _ = check_backups(places, &mut store, &keys.items).unwrap();
            assert!(later.exists());
        }
        let _ = confirm_restore(places, &mut store, &keys.items).unwrap();
        assert!(!later.exists());
    }

    /// Two computers have the same vault and code. The backup of the other one is newer, but only
    /// this one has the last login.
    #[test]
    fn a_newer_backup_can_lack_something_too() {
        let setup = setup();
        let places = &setup.places;
        let later = setup.save("only here", "old");
        let (_folder, others) = tests::places();
        let theirs = Contents {
            made: now() + 10,
            ..setup.contents.clone()
        };
        let theirs = backup::write(&others.backups, &setup.code.backup_key(), &theirs).unwrap();
        let restore = |backup: &Path| {
            let restored = restore(places, backup, &setup.code, &"x".into(), COST, false).unwrap();
            let paths = restored.other_backups.into_iter().map(|it| it.path);
            paths.collect::<Vec<_>>()
        };
        assert_eq!(restore(&theirs), std::slice::from_ref(&later));
        // This one has all that is in the others.
        assert_eq!(restore(&later), [] as [PathBuf; 0]);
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

    #[cfg(unix)]
    #[test]
    fn a_pipe_in_place_of_a_file_is_not_waited_for() {
        for name in ["vault", "sign-ins", "in-use", device::FILE_NAME] {
            let setup = setup();
            let places = setup.places.clone();
            let path = places.folder.join(name);
            let _ = fs::remove_file(&path);
            files::make_pipe(&path);
            let key = setup.device.key.derive("a copy");
            let (sender, receiver) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let result = match name {
                    "vault" => store::unlock(&places.vault(), &"old".into(), &key).is_ok(),
                    "sign-ins" => open_sign_ins(&places, &key, &key).is_ok(),
                    "in-use" => places.lock().is_ok(),
                    _ => device::load(&places.folder).is_ok(),
                };
                sender.send(result)
            });
            let result = receiver.recv_timeout(Duration::from_secs(2));
            // The sign-ins can always start again without any.
            assert_eq!(result, Ok(name == "sign-ins"), "{name}");
        }
    }
}
