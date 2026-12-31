//! What the person does in the vault's own window. This ignores all pauses, as they are there for
//! websites, and never counts as something that a website did.

use std::sync::mpsc::{Receiver, Sender, SyncSender, sync_channel};

use super::{Event, Known, No, Question, Refusals, Session, Surroundings};
use crate::crypto::PasswordCost;
use crate::desk::{Command, Overview, Reply};
use crate::model::{About, Contents, Entry, History, Item, ItemId, Login};
use crate::recovery::TransferCode;
use crate::secret::SecretString;
use crate::setup::{Deletion, Notices};
use crate::sites::Name;
use crate::store::{Keys, Store};
use crate::strength::{Strength, judge};
use crate::transfer::Report;
use crate::{Error, Result, backup, device, harden, setup, transfer};

/// A command with the way back to the window.
pub(super) struct Order {
    command: Command,
    reply: ReplyTo,
}

/// Gives exactly one reply, also if nobody looks at the order any more.
struct ReplyTo(Option<SyncSender<Reply>>);

impl ReplyTo {
    fn give(&mut self, reply: Reply) {
        if let Some(window) = self.0.take() {
            // There is room for one. If the window doesn't want it any more, that's fine.
            let _ = window.try_send(reply);
        }
    }
}

impl Drop for ReplyTo {
    fn drop(&mut self) {
        self.give(Reply::Failed(Error::Refused("the browser has closed")));
    }
}

/// Lets the vault's window do things, while [`Session::serve`] runs on another thread.
#[derive(Clone)]
pub struct Orders {
    orders: Sender<Order>,
    events: SyncSender<Event>,
}

impl Orders {
    pub(super) fn new(orders: Sender<Order>, events: SyncSender<Event>) -> Self {
        Self { orders, events }
    }

    /// Never waits. There is exactly one reply, also if the browser has closed. It can take long, as
    /// the vault may ask the person something first.
    pub fn send(&self, command: Command) -> Receiver<Reply> {
        let (sender, reply) = sync_channel(1);
        let order = Order {
            command,
            reply: ReplyTo(Some(sender)),
        };
        // If the session has ended, this drops the order, which replies.
        let _ = self.orders.send(order);
        // Only wakes the session. If there is no room, it's awake already.
        let _ = self.events.try_send(Event::OrderWaiting);
        reply
    }
}

impl From<No> for Reply {
    fn from(no: No) -> Self {
        match no {
            No::Declined => Self::Declined,
            No::Failed(error) => Self::Failed(error),
        }
    }
}

fn refuse_weak(password: &SecretString) -> Result<()> {
    match judge(password) {
        Strength::Weak(why) => Err(Error::Refused(why)),
        Strength::Good => Ok(()),
    }
}

fn cost() -> Result<PasswordCost> {
    #[cfg(test)]
    return Ok(PasswordCost::FOR_TESTS);
    #[cfg(not(test))]
    setup::cost_for_this_computer()
}

impl<S: Surroundings> Session<S> {
    /// For the vault's own window.
    pub fn orders(&self) -> Orders {
        self.to_orders.clone()
    }

    pub(super) fn follow_orders(&mut self) {
        while let Ok(Order { command, mut reply }) = self.orders.try_recv() {
            reply.give(self.obey(command));
        }
    }

    /// Does what the person wants. Only for the vault's own window, never for the browser.
    pub fn obey(&mut self, command: Command) -> Reply {
        self.lock_if_due();
        self.carry_out(command).unwrap_or_else(Reply::from)
    }

    fn carry_out(&mut self, command: Command) -> std::result::Result<Reply, No> {
        Ok(match command {
            Command::Look => Reply::Overview(Box::new(self.overview())),
            Command::Create {
                password,
                code,
                although_backups_exist: anyway,
            } => {
                refuse_weak(&password)?;
                let places = self.places.clone();
                if !anyway {
                    setup::refuse_with_backups(&places)?;
                }
                let first = if places.has_vault() {
                    None
                } else {
                    self.prepare_device()?
                };
                let device = self.device()?;
                let made = setup::create(&places, &password, device, cost()?, &code);
                // After other errors, the new vault may be there and need it.
                if matches!(made, Err(Error::Refused(_)))
                    && places.has_vault()
                    && let Some(written) = first
                {
                    let _ = device::give_up(&places.folder, &written);
                    self.device = None;
                }
                if made.is_err()
                    && self.known.is_none()
                    && let Ok(found) = device::load(&places.folder)
                {
                    // The person's own files may have come back, with another secret.
                    self.device = Some(found);
                }
                let (store, keys) = made?;
                self.stored_files.clear();
                // Of a vault that is gone. If this fails, the person hears that they don't fit.
                let _ = setup::remove_sign_ins(&places);
                self.start_with(Ok(store), keys)
            }
            Command::Unlock => {
                self.unlock_by_person()?;
                Reply::Done
            }
            Command::Lock => {
                self.lock();
                Reply::Done
            }
            Command::Show(id) => Reply::Login(Box::new(self.show(id)?)),
            Command::Shown(id) => {
                self.opened()?;
                self.shown = Some(id);
                Reply::Done
            }
            Command::Save { id, before, login } => {
                self.save(id, &before, *login)?;
                self.back_up();
                Reply::Done
            }
            Command::Delete {
                id,
                also_from_backups,
                although_last_copies: anyway,
            } => {
                let places = self.places.clone();
                let open = self.opened()?;
                if also_from_backups {
                    match setup::delete_for_good(&places, &mut open.store, &open.key, id, anyway)? {
                        Deletion::Done => {}
                        Deletion::InForeignBackups(kept) => {
                            return Ok(Reply::InForeignBackups(kept));
                        }
                        Deletion::LastCopies(lost) => return Ok(Reply::LastCopies(lost)),
                    }
                } else {
                    open.store.remove(id, &open.key)?;
                    self.back_up();
                }
                Reply::Done
            }
            Command::ReadCsv(path) => Reply::Csv(Box::new(transfer::read_csv(&path)?)),
            Command::StoreCsv(mut import) => {
                import.add_confirmed();
                let logins = import.logins.iter().cloned();
                let entries: Vec<_> = logins.map(|it| Entry::new(Item::Login(it))).collect();
                let stored = self.store_all(&entries)?;
                transfer::check_stored(&import, &stored)?;
                if transfer::check_import(&import, &stored).is_ok() {
                    self.stored_files.push(import.file.clone());
                }
                Reply::CsvStored(import.logins.len())
            }
            Command::ReadTransfer { path, code } => {
                let (mut contents, unreadable_addresses, file) =
                    transfer::read_sealed(&path, |salt| code.key(salt))?;
                let backups = self.places.backups.clone();
                let open = self.opened()?;
                let key = open.store.backup_key(&open.key)?;
                backup::renew_ids(&backups, &key, &mut contents.items);
                let stored = self.store_all(&contents.items)?;
                let report = Report {
                    unreadable_addresses,
                    ..transfer::verify(&contents, &stored)?
                };
                self.stored_files.push(file.clone());
                Reply::TransferStored { report, file }
            }
            Command::DeleteFile { path, read } => {
                if !self.stored_files.contains(&read) {
                    return Err(Error::Refused("not everything in this file is stored").into());
                }
                transfer::delete_file(&path, &read)?;
                Reply::Done
            }
            Command::ExportCsv(path) => {
                let contents = self.contents_for(&Question::ExportCsv)?;
                let folder = &self.places.folder;
                Reply::CsvWritten(Box::new(transfer::write_csv(folder, &path, &contents)?))
            }
            Command::WriteTransfer(path) => {
                let contents = Contents {
                    // Those are only about the backups on this computer.
                    replaced_backup_keys: Vec::new(),
                    history: History::default(),
                    ..self.contents_for(&Question::WriteTransfer)?
                };
                let code = TransferCode::generate();
                transfer::write_sealed(&path, &contents, |salt| code.key(salt))?;
                Reply::TransferWritten(code)
            }
            Command::ChangePassword {
                old,
                new,
                code,
                although_not_confirmed: sure,
            } => {
                refuse_weak(&new)?;
                let places = self.places.clone();
                // Read only once, and all goes by that. Otherwise this could be about an older vault that
                // has the same password.
                let file = self.file()?;
                if self.items.is_none() {
                    let keys = self.try_password(&file, &old)?;
                    self.is_known(&keys.items)?;
                }
                // With a new code, those in the file move to a new key, and it may be damaged.
                if let Some(open) = &mut self.sign_ins {
                    let _ = open.all.repair();
                }
                let (device, code) = (self.device()?, code.as_ref());
                let (store, keys, unfinished) = setup::change_password(
                    &places,
                    &file,
                    &old,
                    &new,
                    device,
                    cost()?,
                    code,
                    sure,
                )?;
                match self.start_with(Ok(store), keys) {
                    Reply::Done => unfinished.into(),
                    reply => reply,
                }
            }
            Command::Restore {
                backup,
                code,
                password,
                may_replace_device: may,
            } => {
                refuse_weak(&password)?;
                // The old vault may still need the secret in memory. If none was opened, that may be of
                // another vault than the file is.
                if self.known.is_some() && self.look_at_vault().is_ok() {
                    let _ = self.prepare_device();
                }
                let restored =
                    setup::restore(&self.places, &backup, &code, &password, cost()?, may)?;
                self.device = Some(restored.device);
                self.stored_files.clear();
                // The browser may have named them already, but not in this vault.
                self.made_up.clear();
                // Only the old vault opened them, and whoever restores one may not be who used that.
                let _ = setup::remove_sign_ins(&self.places);
                // If it can't be opened right now, the next unlock says why.
                let store = Store::load(&self.places.vault(), &restored.keys.items);
                let _ = self.start_with(store, restored.keys);
                Reply::Restored {
                    backup: restored.backup,
                    other_backups: restored.other_backups,
                    of_unknown_codes: restored.of_unknown_codes,
                }
            }
            Command::ConfirmRestore => {
                let places = self.places.clone();
                let open = self.opened()?;
                setup::confirm_restore(&places, &mut open.store, &open.key)?.into()
            }
            Command::ForgetSignIns => {
                self.opened()?;
                if let (Some(key), Some(device)) = (&self.unfit_sign_ins, &self.device)
                    // The right ones may be back by now.
                    && setup::open_sign_ins(&self.places, key, &device.key).is_err()
                {
                    // Before the key goes, so that the person can try again if this fails.
                    setup::remove_sign_ins(&self.places)?;
                }
                let key = self.unfit_sign_ins.take().ok_or(Error::NotFound)?;
                self.load_sign_ins(key)?;
                self.sign_ins_wait = false;
                Reply::Done
            }
            Command::RepairDevice => {
                self.opened()?;
                // Another vault may need the secret that is there.
                let is_there = self.look_at_vault()?;
                let folder = self.places.folder.clone();
                let device = self.device.as_mut().ok_or(Error::NotFound)?;
                device::repair(&folder, device)?;
                self.device_does_not_fit = false;
                if !is_there {
                    self.surroundings.hears_about_backups(Ok(Notices {
                        vault_is_missing: true,
                        ..Notices::default()
                    }));
                }
                Reply::Done
            }
        })
    }

    /// Makes sure that the file has the device secret for a new vault, if there is no other one. Returns
    /// what [`device::give_up`] needs if this has made the first one.
    fn prepare_device(&mut self) -> Result<Option<device::Hash>> {
        let folder = &self.places.folder;
        match (&mut self.device, device::load(folder)) {
            (Some(device), Ok(found)) if found.key == device.key => {}
            // A vault that is only away for now may still need the one in memory.
            (Some(device), _) => device::repair(folder, device)?,
            (device, Ok(found)) => *device = Some(found),
            (device, Err(Error::NotFound)) => {
                let (first, written) = device::create_first(folder)?;
                *device = Some(first);
                return Ok(Some(written));
            }
            // Nothing here needs the old one, and it's only set aside.
            (device, Err(_)) => *device = Some(device::create(folder)?),
        }
        Ok(None)
    }

    fn overview(&self) -> Overview {
        let method = self.surroundings.method();
        let open = self.items.as_ref();
        let mut never_save = Vec::new();
        let items = open.map(|open| {
            let mut items = open.store.list().to_vec();
            items.sort_by_cached_key(|it| it.about.look().1.to_lowercase());
            items.retain(|it| match &it.about {
                About::NeverSave { site } => {
                    never_save.push((it.id, site.clone()));
                    false
                }
                _ => true,
            });
            items
        });
        Overview {
            exists: self.places.has_vault(),
            items,
            method: method.filter(|_| self.sealed.is_some()),
            method_needs_password: method.is_some() && self.sealed.is_none(),
            protection: self.device.as_ref().map(|device| device.protection),
            keys_may_be_swapped: harden::keys_may_be_swapped(),
            never_save,
            restore_not_confirmed: open.is_some_and(|open| {
                // In doubt, the person looks once more.
                !setup::is_confirmed(&self.places, &open.store).unwrap_or(false)
            }),
            sign_ins_do_not_fit: self.unfit_sign_ins.is_some(),
            device_does_not_fit: self.device_does_not_fit,
            backups: backup::list(&self.places.backups).unwrap_or_default(),
        }
    }

    pub(super) fn unlock_by_person(&mut self) -> std::result::Result<(), No> {
        let proof = self.ask_person(&Question::UnlockByPerson)?;
        self.open_proved(proof)?;
        self.refusals = Refusals::default();
        Ok(())
    }

    /// Opens a vault with new keys, for a password that the person has just typed. The vault has
    /// changed already, so a failure here is no reason to say that it hasn't.
    fn start_with(&mut self, store: Result<Store>, keys: Keys) -> Reply {
        self.lock();
        // If the key is the same, the ones in memory are of use even if the file can't be read.
        (self.sign_ins).take_if(|open| open.key != keys.sign_ins);
        self.known = Some(Known::new(&keys.items, None));
        match self.open_with(store, keys.items, Some(keys.sign_ins)) {
            Ok(()) => {
                self.refusals = Refusals::default();
                Reply::Done
            }
            Err(error) => Reply::Unfinished(error),
        }
    }

    fn show(&mut self, id: ItemId) -> std::result::Result<Login, No> {
        let summary = self.opened()?.store.list().iter().find(|it| it.id == id);
        let About::Login { name, .. } = &summary.ok_or(Error::NotFound)?.about else {
            return Err(Error::Refused("only a login has a password").into());
        };
        let login = Name::new(name);
        if !self.was_just_checked() || self.shown.is_some_and(|shown| shown != id) {
            self.prove_person(&Question::ShowPassword { login })?;
        }
        self.shown = Some(id);
        let open = self.opened()?;
        match open.store.get(id, &open.key)? {
            Item::Login(login) => Ok(login),
            _ => Err(Error::NotFound.into()),
        }
    }

    fn save(&mut self, id: Option<ItemId>, before: &Login, mut login: Login) -> Result<()> {
        let open = self.opened()?;
        if let Some(id) = id {
            let Item::Login(mut old) = open.store.get(id, &open.key)? else {
                return Err(Error::Refused("only a login can be changed"));
            };
            // The window can't change these, and a website may have added one since.
            login.approved_sites.clone_from(&old.approved_sites);
            // Otherwise an old password could come back, or an address without https.
            let has_changed = Login {
                approved_sites: old.approved_sites.clone(),
                ..before.clone()
            } != old;
            if has_changed {
                return Err(Error::Refused(
                    "this login has changed since you began, so write down your changes and open \
                     it again",
                ));
            }
            old.replace_password(login.password);
            login.password = old.password;
            login.previous = old.previous;
        }
        open.store.put(id, &Item::Login(login), &open.key)?;
        // The browser doesn't know this password: see [`Session::name_login`].
        self.made_up.retain(|it| Some(*it) != id);
        Ok(())
    }

    /// Adds these and makes a backup. Returns everything as it is on the disk now, because only that
    /// proves that something is stored.
    fn store_all(&mut self, entries: &[Entry]) -> Result<Contents> {
        let vault = self.places.vault();
        // One of them may come back with a password that the browser doesn't know.
        self.made_up.clear();
        let open = self.opened()?;
        open.store.add_all(entries, &open.key)?;
        let stored = Store::load(&vault, &open.key)?.contents(&open.key)?;
        self.back_up();
        Ok(stored)
    }

    /// Everything, once the person has proved who they are for exactly this.
    fn contents_for(&mut self, question: &Question) -> std::result::Result<Contents, No> {
        self.prove_person(question)?;
        let open = self.opened()?;
        Ok(open.store.contents(&open.key)?)
    }
}
