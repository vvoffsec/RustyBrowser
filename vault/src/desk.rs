//! What the person can do in the vault's own window. The browser can't ask for any of this.
//!
//! The window sends a [`Command`] with [`crate::session::Orders`], and gets a [`Reply`]. In between,
//! the session may ask the person something through [`crate::session::Surroundings`], as it does for
//! websites. So the window must never wait for a reply without still showing questions.

use std::path::PathBuf;

use crate::backup::{Backup, Named};
use crate::device::Protection;
use crate::model::{ItemId, Login, Summary};
use crate::presence::Method;
use crate::recovery::{RecoveryCode, TransferCode};
use crate::secret::SecretString;
use crate::setup::LastCopy;
use crate::transfer::{Export, FileId, Import, Report};
use crate::{Error, setup};

/// Everything that needs an open vault fails with [`Error::Locked`] otherwise. Weak master passwords
/// are refused, with the reason from [`crate::strength::judge`].
pub enum Command {
    Look,
    /// Refused with [`Error::Refused`] if there are backups, unless `although_backups_exist`.
    Create {
        password: SecretString,
        code: RecoveryCode,
        although_backups_exist: bool,
    },
    /// Asks the person with [`crate::session::Question::UnlockByPerson`].
    Unlock,
    Lock,
    /// One login with its password. Asks who is there first, unless the person was just checked and
    /// no other login was shown since then.
    Show(ItemId),
    /// A login that was being edited when the vault was locked is on the screen again. It counts as
    /// the one that was shown, so any other one needs a check of its own.
    Shown(ItemId),
    /// A new login without `id`. A changed password keeps the old one, whatever `previous` says.
    /// Refused if the login isn't the same as `before` any more, such as when a website has changed
    /// the password while the person was editing.
    Save {
        id: Option<ItemId>,
        /// What the edit began from: [`Reply::Login`]. Empty for a new login.
        before: Box<Login>,
        login: Box<Login>,
    },
    /// Without `also_from_backups`, older backups still have it. With it, all backups that have it are
    /// removed once there is a new one without it. If that fails, the item is still there, and so it is
    /// after [`Reply::InForeignBackups`] and [`Reply::LastCopies`].
    Delete {
        id: ItemId,
        also_from_backups: bool,
        /// The person knows what else is lost: see [`Reply::LastCopies`].
        although_last_copies: bool,
    },
    /// Only reads the file.
    ReadCsv(PathBuf),
    /// Stores what [`Command::ReadCsv`] found, once the person has answered about each of
    /// `other_sites`, and checks that everything is there.
    StoreCsv(Box<Import>),
    /// Stores everything from the encrypted file of another RustyBrowser, and checks that it's there.
    ReadTransfer {
        path: PathBuf,
        code: TransferCode,
    },
    /// For the file of an import. Refused unless everything in it was read and is stored.
    DeleteFile {
        path: PathBuf,
        read: FileId,
    },
    /// Writes all passwords without encryption, to a new file. Always asks who is there first, which
    /// also opens a locked vault.
    ExportCsv(PathBuf),
    /// Writes a new encrypted file for another RustyBrowser. Always asks who is there first.
    WriteTransfer(PathBuf),
    /// `code` is a new recovery code, for when the old password or code may be known to others.
    ChangePassword {
        old: SecretString,
        new: SecretString,
        code: Option<RecoveryCode>,
        /// See [`setup::change_password`].
        although_not_confirmed: bool,
    },
    Restore {
        backup: PathBuf,
        code: RecoveryCode,
        password: SecretString,
        may_replace_device: bool,
    },
    /// The person is sure that nothing is missing after a restore.
    ConfirmRestore,
    /// Removes saved sign-ins that don't fit this vault: see [`Overview::sign_ins_do_not_fit`].
    ForgetSignIns,
    /// Writes the device secret again in place of one that doesn't fit, which is set aside: see
    /// [`Overview::device_does_not_fit`].
    RepairDevice,
}

pub enum Reply {
    Done,
    Overview(Box<Overview>),
    Login(Box<Login>),
    Csv(Box<Import>),
    /// This many logins are stored.
    CsvStored(usize),
    TransferStored {
        report: Report,
        file: FileId,
    },
    /// What the file can't say. `csv` is empty here.
    CsvWritten(Box<Export>),
    TransferWritten(TransferCode),
    Restored {
        /// What was restored, and when it was made.
        backup: Backup,
        other_backups: Vec<Backup>,
        of_unknown_codes: Vec<PathBuf>,
    },
    /// The item isn't deleted, because these backups have it, are damaged or can't be read, and the
    /// vault never removes them: see [`setup::Notices::foreign`].
    InForeignBackups(Vec<PathBuf>),
    /// The item isn't deleted, because only backups that would go with it still have these.
    LastCopies(Vec<LastCopy>),
    /// It worked, but something that belongs to it didn't, and the next unlock tries again.
    Unfinished(Error),
    Failed(Error),
    /// The person said no, or wasn't there.
    Declined,
}

impl From<setup::Unfinished> for Reply {
    fn from(unfinished: setup::Unfinished) -> Self {
        unfinished.0.map_or(Self::Done, Self::Unfinished)
    }
}

/// What the window shows first.
pub struct Overview {
    pub exists: bool,
    /// All logins and passkeys while the vault is open, in the order of their names.
    pub items: Option<Vec<Summary>>,
    /// The websites that the person wants no offers for to save a login, while the vault is open. The
    /// person ends that with [`Command::Delete`].
    pub never_save: Vec<(ItemId, String)>,
    /// What opens the vault again, besides the master password.
    pub method: Option<Method>,
    /// This computer has a method, but it works only once the master password was typed again, as
    /// after Windows Hello was just turned on.
    pub method_needs_password: bool,
    /// Nothing if the device secret doesn't work. Then only the recovery code helps, with
    /// `may_replace_device`.
    pub protection: Option<Protection>,
    pub keys_may_be_swapped: bool,
    /// A vault was restored, and the person hasn't said yet that nothing is missing. Only known
    /// while the vault is open.
    pub restore_not_confirmed: bool,
    /// The saved sign-ins don't fit this vault. Either it isn't the one that the person used before, or
    /// their file is damaged, or something was interrupted. Until they decide, no sign-ins are given or saved.
    pub sign_ins_do_not_fit: bool,
    /// At the next start, the file with the device secret wouldn't open this vault, and only the
    /// recovery code would help.
    pub device_does_not_fit: bool,
    /// The newest first. Names and times are only hints.
    pub backups: Vec<Named>,
}
