//! Taking passwords to and from other programs, and whole vaults to another RustyBrowser.

mod csv;
mod sealed;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::Serialize;
use zeroize::Zeroizing;

pub use self::csv::{Export, Import, check_import, export_csv, import_csv};
pub use self::sealed::{Report, read_sealed, verify, write_sealed};
use crate::files::sync_folder_of;
use crate::{Error, Result, crypto};

/// Overwrites a file and removes it, so that its contents can't simply be undeleted.
///
/// This isn't a promise that nothing is left. SSDs and some file systems write new data to a new
/// place and keep the old data for a while. Synced folders, backups and snapshots have copies of
/// their own that this can't reach. Tell the person so.
pub fn delete_file(path: &Path) -> Result<()> {
    // Through a link, this would destroy one file and remove another.
    let about = fs::symlink_metadata(path)?;
    if !about.is_file() {
        return Err(Error::Refused("this isn't an ordinary file"));
    }
    let mut file = OpenOptions::new().write(true).open(path)?;
    let mut left = about.len();
    // Random, because some file systems don't really write zeros.
    let mut noise = vec![0; 64 * 1024];
    while left > 0 {
        crypto::random(&mut noise);
        let size = left.min(noise.len() as u64);
        file.write_all(&noise[..size as usize])?;
        left -= size;
    }
    file.sync_all()?;
    drop(file);
    fs::remove_file(path)?;
    sync_folder_of(path)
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
            fs::write(&path, vec![b'x'; size]).unwrap();
            // A second name for the same contents shows what is left on the disk.
            let second = folder.path().join("second");
            fs::hard_link(&path, &second).unwrap();
            delete_file(&path).unwrap();
            assert!(!path.exists());
            let left = fs::read(&second).unwrap();
            assert_eq!(left.len(), size);
            assert!(size < 100 || !left.windows(16).any(|part| part == [b'x'; 16]));
            fs::remove_file(second).unwrap();
        }
        assert!(matches!(delete_file(&path), Err(Error::NotFound)));
        assert!(delete_file(folder.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_links() {
        let folder = tempfile::tempdir().unwrap();
        let (target, link) = (folder.path().join("target"), folder.path().join("link"));
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(delete_file(&link), Err(Error::Refused(_))));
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
