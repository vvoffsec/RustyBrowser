//! Taking passwords to and from other programs, and whole vaults to another RustyBrowser.

mod csv;
#[cfg_attr(windows, path = "new_file/windows.rs")]
#[cfg_attr(not(windows), path = "new_file/unix.rs")]
mod new_file;
mod sealed;

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use zeroize::Zeroizing;

pub use self::csv::{
    Export, Import, OtherSite, check_import, check_stored, export_csv, import_csv, read_csv,
    write_csv,
};
pub use self::sealed::{Report, read_sealed, verify, write_sealed};
use crate::files::sync_folder_of;
use crate::model::{Address, Matching};
use crate::secret::encode;
use crate::sites::is_unreadable;
use crate::window::folders::is_elsewhere;
use crate::{Error, Result, crypto, files};

/// In bytes. No system allows longer ones.
const LONGEST_PATH: u64 = 128 * 1024;

/// Recognizes the contents of a file that was read, so that no other one gets deleted.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FileId {
    size: u64,
    print: Zeroizing<Fingerprint>,
}

impl FileId {
    pub fn of(data: &[u8]) -> Self {
        Self {
            size: data.len() as u64,
            print: Zeroizing::new(crypto::sha256(data)),
        }
    }

    fn check(&self, file: &mut File) -> Result<()> {
        const OTHER: Error = Error::Refused("the file has changed since it was read");

        if file.metadata()?.len() != self.size {
            return Err(OTHER);
        }
        let mut data = Zeroizing::new(vec![0; self.size as usize]);
        file.read_exact(&mut data)?;
        if Self::of(&data) == *self {
            Ok(())
        } else {
            Err(OTHER)
        }
    }
}

impl fmt::Debug for FileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("FileId(..)")
    }
}

/// Overwrites a file and removes it, so that its contents can't simply be undeleted. Only if it
/// still is what was read: a newer export may have taken its name.
///
/// This isn't a promise that nothing is left. SSDs and some file systems write new data to a new
/// place and keep the old data for a while. Synced folders, backups and snapshots have copies of
/// their own that this can't reach. Tell the person so.
pub fn delete_file(path: &Path, read: &FileId) -> Result<()> {
    check_ordinary(path)?;
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    read.check(&mut file)?;
    let noise = overwrite(&mut file, read.size)?;
    drop(file);
    // Another file can take the name while this one is overwritten.
    check_ordinary(path)?;
    FileId::of(&noise).check(&mut File::open(path)?)?;
    fs::remove_file(path)?;
    sync_folder_of(path)
}

/// Returns what is there instead now. It's random, because some file systems don't really write zeros.
fn overwrite(file: &mut File, size: u64) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut noise = vec![0; size as usize];
    crypto::random(&mut noise);
    file.write_all(&noise)?;
    file.sync_all()?;
    Ok(noise)
}

/// The names of the notes about exports, before a random number.
const NOTE: &str = "export-";

/// Writes down where an export goes, before there is anything. Returns the note, which has to go once
/// the export has ended.
fn begin_export(vault_folder: &Path, path: &Path) -> Result<PathBuf> {
    let text = (path.to_str()).ok_or(Error::Refused("the name of the file has unusual letters"))?;
    let folder = path.parent().map(number_of).unwrap_or_default();
    let number = u64::from_le_bytes(crypto::random_array());
    let note = vault_folder.join(format!("{NOTE}{number:016x}"));
    files::replace(&note, format!("{folder}\n{text}").as_bytes())?;
    Ok(note)
}

/// Tells a folder from the empty one that is in its place while its drive isn't mounted. Empty if
/// nobody knows.
#[cfg(unix)]
fn number_of(folder: &Path) -> String {
    use std::os::unix::fs::MetadataExt;

    fs::metadata(folder).map_or_else(|_| String::new(), |about| about.ino().to_string())
}

/// On Windows, a drive that isn't there usually takes its letter with it.
#[cfg(not(unix))]
fn number_of(_folder: &Path) -> String {
    String::new()
}

/// The files of exports that were still being written when the vault ended, such as in a crash. They
/// have passwords without encryption. The vault doesn't delete them itself, because they may be
/// complete, or another file may have the name now.
pub fn unfinished_exports(vault_folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for Note {
        note,
        folder,
        finished,
        path,
    } in notes(vault_folder)
    {
        // No export goes there, and only a look could sign in to that computer.
        if is_elsewhere(&path) {
            continue;
        }
        if fs::symlink_metadata(&path).is_ok() {
            if finished.is_empty() || path.parent().map(number_of) != Some(finished) {
                found.push(path);
            }
        } else if path.parent().is_none_or(|it| {
            // Not if the drive is only unplugged.
            it.is_dir() && (folder.is_empty() || folder == number_of(it))
        }) {
            let _ = fs::remove_file(note);
        }
    }
    found
}

/// What [`begin_export`] wrote down.
struct Note {
    /// Its own file.
    note: PathBuf,
    /// See [`number_of`].
    folder: String,
    /// The number of another folder in the same place, where a later export has finished.
    finished: String,
    /// Where the export goes.
    path: PathBuf,
}

fn notes(vault_folder: &Path) -> Vec<Note> {
    let mut found = Vec::new();
    for entry in fs::read_dir(vault_folder).into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().starts_with(NOTE) {
            continue;
        }
        let Ok(text) = files::read(&entry.path(), LONGEST_PATH) else {
            continue;
        };
        let text = String::from_utf8_lossy(&text);
        let (folders, path) = text.split_once('\n').unwrap_or(("", &text));
        let (folder, finished) = folders.split_once(' ').unwrap_or((folders, ""));
        found.push(Note {
            note: entry.path(),
            folder: folder.into(),
            finished: finished.into(),
            path: path.into(),
        });
    }
    found
}

/// Removes all notes about a file, also older ones: a new export can only be there if what they were
/// about is gone. But if the folder is another one now, theirs may be on a drive that comes back.
fn end_export(vault_folder: &Path, path: &Path) {
    let here = path.parent().map(number_of).unwrap_or_default();
    for Note { note, folder, .. } in notes(vault_folder).into_iter().filter(|it| it.path == path) {
        // If this fails, the vault names a file too many.
        let _ = if folder.is_empty() || folder == here {
            fs::remove_file(note).map_err(Error::from)
        } else {
            files::replace(
                &note,
                format!("{folder} {here}\n{}", path.display()).as_bytes(),
            )
        };
    }
}

/// Writes a file that didn't exist before and that only the person can read, and checks it.
fn create(path: &Path, data: &[u8]) -> Result<()> {
    // Neither a file nor a link may be there, wherever it leads.
    let mut file = new_file::create(path).map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => Error::Refused("there is already a file with this name"),
        _ => error.into(),
    })?;
    let written = file.write_all(data).and_then(|()| file.sync_all());
    let result = written.map_err(Error::from).and_then(|()| {
        if *files::read(path, data.len() as u64)? != *data {
            return Err(Error::Damaged("the disk didn't keep what was written"));
        }
        sync_folder_of(path)
    });
    if result.is_err() {
        // Some passwords may be there already.
        if let Ok(about) = file.metadata() {
            let _ = overwrite(&mut file, about.len());
        }
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

/// Through a link, this would destroy one file and remove another.
fn check_ordinary(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.is_file() {
        Ok(())
    } else {
        Err(Error::Refused("this isn't an ordinary file"))
    }
}

/// Takes out addresses that look like those of websites, but nobody can say of which. Returns how
/// many. What the person ruled out stays, as the login would fit more websites without it.
fn leave_out_unreadable(addresses: &mut Vec<Address>) -> usize {
    let before = addresses.len();
    addresses.retain(|it| it.matching == Matching::Never || !is_unreadable(&it.url));
    before - addresses.len()
}

fn to_bytes(value: &impl Serialize) -> Zeroizing<Vec<u8>> {
    encode(value, usize::MAX).expect("our own types always fit")
}

/// Identifies contents exactly. It's secret too, because it allows guessing a weak password.
type Fingerprint = [u8; 32];

fn fingerprint(value: &impl Serialize) -> Fingerprint {
    crypto::sha256(&to_bytes(value))
}

/// Whether everything in `wanted` is also in `there`, as many times.
fn all_there(
    mut wanted: Zeroizing<Vec<Fingerprint>>,
    mut there: Zeroizing<Vec<Fingerprint>>,
) -> bool {
    wanted.sort_unstable();
    there.sort_unstable();
    let mut there = there.iter();
    wanted.iter().all(|one| there.any(|other| other == one))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_files() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("passwords.csv");
        for size in [0, 1, 200_000] {
            let data = vec![b'x'; size];
            fs::write(&path, &data).unwrap();
            // A second name for the same contents shows what is left on the disk.
            let second = folder.path().join("second");
            fs::hard_link(&path, &second).unwrap();
            delete_file(&path, &FileId::of(&data)).unwrap();
            assert!(!path.exists());
            let left = fs::read(&second).unwrap();
            assert_eq!(left.len(), size);
            assert!(size < 100 || !left.windows(16).any(|part| part == [b'x'; 16]));
            fs::remove_file(second).unwrap();
        }
        let none = FileId::of(b"");
        assert!(matches!(delete_file(&path, &none), Err(Error::NotFound)));
        assert!(delete_file(folder.path(), &none).is_err());
    }

    #[test]
    fn deletes_only_what_was_read() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("passwords.csv");
        let read = FileId::of(b"url,password\na.test,1\n");
        for newer in ["url,password\na.test,2\n", "url,password\n", ""] {
            fs::write(&path, newer).unwrap();
            assert!(matches!(delete_file(&path, &read), Err(Error::Refused(_))));
            assert_eq!(fs::read(&path).unwrap(), newer.as_bytes());
        }
        assert_eq!(format!("{read:?}"), "FileId(..)");
    }

    #[test]
    fn new_files_are_only_for_the_person() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("new");
        create(&path, b"passwords").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"passwords");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        }
        assert!(matches!(create(&path, b"others"), Err(Error::Refused(_))));
        assert_eq!(fs::read(&path).unwrap(), b"passwords");
        delete_file(&path, &FileId::of(b"passwords")).unwrap();
        let nowhere = folder.path().join("missing").join("new");
        assert!(matches!(create(&nowhere, b"x"), Err(Error::NotFound)));
    }

    #[test]
    fn a_file_that_could_not_be_finished_is_removed() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("passwords.csv");
        let _broken = files::no_folder_sync();
        assert!(matches!(create(&path, b"passwords"), Err(Error::Io(_))));
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_export_that_was_interrupted_is_remembered() {
        let folder = tempfile::tempdir().unwrap();
        let vault = folder.path().join("vault");
        fs::create_dir(&vault).unwrap();
        let count = || fs::read_dir(&vault).unwrap().count();
        let path = folder.path().join("passwords.csv");
        write_csv(&vault, &path, &Default::default()).unwrap();
        assert!(write_csv(&vault, &path, &Default::default()).is_err());
        assert_eq!((count(), unfinished_exports(&vault).len()), (0, 0));

        // If the drive fails, nobody knows what is left on it.
        let on_failing = folder.path().join("failing").join("passwords.csv");
        assert!(write_csv(&vault, &on_failing, &Default::default()).is_err());
        assert_eq!((count(), unfinished_exports(&vault).len()), (1, 0));
        fs::create_dir(on_failing.parent().unwrap()).unwrap();
        fs::write(&on_failing, "").unwrap();
        assert_eq!(
            unfinished_exports(&vault),
            std::slice::from_ref(&on_failing)
        );
        fs::remove_file(on_failing).unwrap();
        assert_eq!((unfinished_exports(&vault).len(), count()), (0, 0));

        // As if the vault was killed before it had finished these.
        let drive = folder.path().join("drive");
        fs::create_dir(&drive).unwrap();
        let on_drive = drive.join("passwords.csv");
        for path in [&path, &on_drive, &folder.path().join("not there yet")] {
            begin_export(&vault, path).unwrap();
        }
        fs::write(&on_drive, "").unwrap();
        for _ in 0..2 {
            let mut found = unfinished_exports(&vault);
            found.sort();
            assert_eq!(found, [on_drive.clone(), path.clone()]);
            assert_eq!(count(), 2);
        }
        // Once the drive is back, it's said again.
        let elsewhere = folder.path().join("elsewhere");
        fs::rename(&drive, &elsewhere).unwrap();
        assert_eq!(unfinished_exports(&vault), std::slice::from_ref(&path));
        fs::rename(&elsewhere, &drive).unwrap();
        assert_eq!(unfinished_exports(&vault).len(), 2);
        // Until the person has deleted the files.
        fs::remove_file(path).unwrap();
        fs::remove_file(on_drive).unwrap();
        assert_eq!((unfinished_exports(&vault).len(), count()), (0, 0));
    }

    #[test]
    fn a_finished_export_ends_the_notes_about_its_path() {
        let folder = tempfile::tempdir().unwrap();
        let (vault, path) = (folder.path().join("vault"), folder.path().join("a.csv"));
        fs::create_dir(&vault).unwrap();
        let other = folder.path().join("b.csv");
        fs::write(&other, "").unwrap();
        // The second one is as if the folder was made again since, where folders have numbers.
        begin_export(&vault, &other).unwrap();
        let note = begin_export(&vault, &path).unwrap();
        if !number_of(folder.path()).is_empty() {
            fs::write(note, format!("1\n{}", path.display())).unwrap();
        }
        write_csv(&vault, &path, &Default::default()).unwrap();
        assert_eq!(unfinished_exports(&vault), std::slice::from_ref(&other));

        // One that is refused says nothing about the file that is there.
        begin_export(&vault, &path).unwrap();
        assert!(write_csv(&vault, &path, &Default::default()).is_err());
        assert_eq!(unfinished_exports(&vault).len(), 2);
    }

    /// An empty folder stays where the drive was.
    #[cfg(unix)]
    #[test]
    fn an_export_is_remembered_while_its_drive_is_not_mounted() {
        let folder = tempfile::tempdir().unwrap();
        let (vault, drive) = (folder.path().join("vault"), folder.path().join("drive"));
        for path in [&vault, &drive] {
            fs::create_dir(path).unwrap();
        }
        let path = drive.join("passwords.csv");
        begin_export(&vault, &path).unwrap();
        fs::write(&path, "").unwrap();
        let elsewhere = folder.path().join("elsewhere");
        fs::rename(&drive, &elsewhere).unwrap();
        fs::create_dir(&drive).unwrap();
        assert_eq!(unfinished_exports(&vault).len(), 0);
        fs::remove_dir(&drive).unwrap();
        fs::rename(&elsewhere, &drive).unwrap();
        assert_eq!(unfinished_exports(&vault), std::slice::from_ref(&path));
        fs::remove_file(&path).unwrap();
        assert_eq!(unfinished_exports(&vault).len(), 0);
        assert_eq!(fs::read_dir(&vault).unwrap().count(), 0);
    }

    /// As with two memory sticks that have the same place, one after the other.
    #[cfg(unix)]
    #[test]
    fn an_export_on_another_drive_does_not_hide_an_unfinished_one() {
        let folder = tempfile::tempdir().unwrap();
        let [vault, drive, first, second] =
            ["vault", "drive", "first", "second"].map(|name| folder.path().join(name));
        for path in [&vault, &drive, &second] {
            fs::create_dir(path).unwrap();
        }
        let path = drive.join("passwords.csv");
        begin_export(&vault, &path).unwrap();
        fs::write(&path, "").unwrap();
        fs::rename(&drive, &first).unwrap();
        fs::rename(&second, &drive).unwrap();
        // Nobody knows about a file there that didn't come from a finished export.
        fs::write(&path, "").unwrap();
        assert_eq!(unfinished_exports(&vault).len(), 1);
        for _ in 0..2 {
            fs::remove_file(&path).unwrap();
            write_csv(&vault, &path, &Default::default()).unwrap();
            assert_eq!(unfinished_exports(&vault).len(), 0);
        }
        fs::rename(&drive, &second).unwrap();
        fs::rename(&first, &drive).unwrap();
        assert_eq!(unfinished_exports(&vault), std::slice::from_ref(&path));
        fs::remove_file(&path).unwrap();
        assert_eq!(unfinished_exports(&vault).len(), 0);
        assert_eq!(fs::read_dir(&vault).unwrap().count(), 0);
    }

    /// Windows signs in to such a computer by itself. The name also leads to a file here on Unix, so
    /// that this shows whether anyone looks.
    #[cfg(unix)]
    #[test]
    fn exports_on_other_computers_are_not_looked_for() {
        let folder = tempfile::tempdir().unwrap();
        let (vault, path) = (folder.path().join("vault"), folder.path().join("a.csv"));
        fs::create_dir(&vault).unwrap();
        fs::write(&path, "").unwrap();
        begin_export(&vault, &path).unwrap();
        assert_eq!(unfinished_exports(&vault).len(), 1);
        let elsewhere = PathBuf::from(format!("/{}", path.display()));
        begin_export(&vault, &elsewhere).unwrap();
        assert_eq!(unfinished_exports(&vault), [path]);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_are_never_made_through_links() {
        let folder = tempfile::tempdir().unwrap();
        let (target, link) = (folder.path().join("target"), folder.path().join("link"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // Also not where the link leads to nothing yet.
        assert!(matches!(create(&link, b"new"), Err(Error::Refused(_))));
        assert!(!target.exists());
        fs::write(&target, "keep").unwrap();
        assert!(matches!(create(&link, b"new"), Err(Error::Refused(_))));
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_links() {
        let folder = tempfile::tempdir().unwrap();
        let (target, link) = (folder.path().join("target"), folder.path().join("link"));
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(
            delete_file(&link, &FileId::of(b"keep")),
            Err(Error::Refused(_))
        ));
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn counts_repeats() {
        let list = |bytes: &[u8]| Zeroizing::new(bytes.iter().map(|byte| [*byte; 32]).collect());
        assert!(all_there(list(&[]), list(&[])));
        assert!(all_there(list(&[3, 1]), list(&[1, 2, 3])));
        assert!(all_there(list(&[1, 1]), list(&[1, 2, 1])));
        assert!(!all_there(list(&[1, 1]), list(&[1, 2])));
        assert!(!all_there(list(&[4]), list(&[1, 2])));
        assert!(!all_there(list(&[1]), list(&[])));
    }
}
