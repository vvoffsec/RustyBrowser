//! Taking passwords to and from other programs, and whole vaults to another RustyBrowser.

mod csv;
mod sealed;

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::Path;

use serde::Serialize;
use zeroize::Zeroizing;

pub use self::csv::{Export, Import, OtherSite, check_import, export_csv, import_csv};
pub use self::sealed::{Report, read_sealed, verify, write_sealed};
use crate::files::sync_folder_of;
use crate::{Error, Result, crypto};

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
    file.rewind()?;
    // Random, because some file systems don't really write zeros.
    let mut noise = vec![0; read.size as usize];
    crypto::random(&mut noise);
    file.write_all(&noise)?;
    file.sync_all()?;
    drop(file);
    // Another file can take the name while this one is overwritten.
    check_ordinary(path)?;
    FileId::of(&noise).check(&mut File::open(path)?)?;
    fs::remove_file(path)?;
    sync_folder_of(path)
}

/// Through a link, this would destroy one file and remove another.
fn check_ordinary(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.is_file() {
        Ok(())
    } else {
        Err(Error::Refused("this isn't an ordinary file"))
    }
}

/// Turns a value into bytes, without leaving copies of secrets behind.
fn to_bytes(value: &impl Serialize) -> Zeroizing<Vec<u8>> {
    let size = postcard::experimental::serialized_size(value).expect("our own types always fit");
    let mut bytes = Zeroizing::new(vec![0; size]);
    postcard::to_slice(value, &mut bytes).expect("the size was just worked out");
    bytes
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
