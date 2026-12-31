//! Writing files so that a crash or power cut leaves either the old or the new contents.

#[cfg(test)]
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs::{self, DirEntry, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::model::now;
use crate::{Error, Result, crypto};

/// Opens a file for reading. Opening or reading a pipe could wait forever, so only a real file will do.
pub fn open(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.read(true);
    never_wait(&mut options);
    const NO_FILE: Error = Error::Damaged("something else is in place of a file");
    let file = options.open(path).map_err(|error| {
        // Windows doesn't open a folder, and only says that this isn't allowed.
        if path.is_dir() { NO_FILE } else { error.into() }
    })?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(NO_FILE)
    }
}

/// Opening a pipe with this fails or returns at once. It changes nothing for real files.
pub fn never_wait(options: &mut OpenOptions) {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(options, libc::O_NONBLOCK);
    #[cfg(not(unix))]
    let _ = options;
}

/// Reads a file, but not one that is far larger than it could be. The contents are wiped after use.
pub fn read(path: &Path, limit: u64) -> Result<Zeroizing<Vec<u8>>> {
    const TOO_LARGE: Error = Error::Damaged("the file is too large");

    let mut file = open(path)?;
    #[cfg(test)]
    if path.extension().is_some_and(|it| it == BAD_SECTOR) {
        return Err(std::io::Error::other("a bad sector").into());
    }
    let size = file.metadata()?.len();
    if size > limit {
        return Err(TOO_LARGE);
    }
    // Made in one go, because a buffer that grows leaves copies behind.
    let mut data = Zeroizing::new(vec![0; size as usize]);
    file.read_exact(&mut data)?;
    if file.read(&mut [0])? != 0 {
        return Err(TOO_LARGE);
    }
    #[cfg(test)]
    if let Some((_, act)) = ONCE_READ.with_borrow_mut(|it| it.take_if(|(it, _)| it == path)) {
        act();
    }
    Ok(data)
}

/// How much may be written. All of these fit together, and a test can lower them all at once.
pub fn limit(most: usize) -> usize {
    #[cfg(test)]
    if LOW_LIMITS.get() {
        return most - 60 * 1024 * 1024;
    }
    most
}

/// Makes a folder that only the person can open.
pub fn make_private_folder(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// Replaces a file. The new contents are on the disk, and were read back, before the old ones go.
pub fn replace(path: &Path, data: &[u8]) -> Result<()> {
    replace_checked(path, data, |_| Ok(()))
}

/// Like [`replace`], but the old contents also stay if `check` fails for what was read back. An
/// error means that the new ones aren't there.
pub fn replace_checked(
    path: &Path,
    data: &[u8],
    check: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<()> {
    write_checked(path, data, check, rename)
}

/// Like [`replace_checked`], but only if nothing is there, also right at the end: the person's own
/// file may come back at any moment, such as from a drive that connects late.
pub fn create_checked(
    path: &Path,
    data: &[u8],
    check: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<()> {
    write_checked(path, data, check, |new, path| {
        // Unlike a rename, this never replaces anything. Some file systems can't do it, so there a
        // moment is left in which a file could come.
        hard_link(new, path).or_else(|_| {
            refuse_existing(path)?;
            rename(new, path)
        })
    })
}

/// A new vault never takes the place of anything.
pub fn refuse_existing(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(Error::Refused("there is a vault already")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_checked(
    path: &Path,
    data: &[u8],
    check: impl FnOnce(&[u8]) -> Result<()>,
    put: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let new_path = without_left_over(path)?;
    let result = write_and_read(&new_path, data)
        .and_then(|written| check(&written))
        .and_then(|()| finish(put(&new_path, path), path, data));
    // Also a second name that a finished file still has.
    let _ = fs::remove_file(&new_path);
    result
}

/// Where [`replace`] writes first. Removes what a crash has left there.
pub fn without_left_over(path: &Path) -> Result<PathBuf> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".new");
    let new_path = path.with_file_name(name);
    // A folder can't be from a crash, and nobody knows whose it is, so it gets another name.
    if fs::remove_file(&new_path).is_err() && fs::symlink_metadata(&new_path).is_ok() {
        move_out_of_the_way(&new_path)?;
    }
    Ok(new_path)
}

/// Comes after the old name of what was in the way, before a random number.
pub const IN_THE_WAY: &str = ".in-the-way-";

pub fn move_out_of_the_way(path: &Path) -> Result<()> {
    let random = u64::from_le_bytes(crypto::random_array());
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!("{IN_THE_WAY}{random:016x}"));
    rename(path, Path::new(&aside))
}

/// Renames a file or a folder. macOS wants a folder to be writable for that, and Linux only if it moves
/// to another folder.
fn rename(from: &Path, to: &Path) -> Result<()> {
    let result = fs::rename(from, to);
    #[cfg(unix)]
    if (result.as_ref()).is_err_and(|error| error.kind() == ErrorKind::PermissionDenied)
        && let Ok(details) = fs::symlink_metadata(from)
        && details.is_dir()
    {
        use std::os::unix::fs::PermissionsExt;

        let before = details.permissions();
        fs::set_permissions(from, PermissionsExt::from_mode(before.mode() | 0o200))?;
        let result = fs::rename(from, to);
        let _ = fs::set_permissions(if result.is_ok() { to } else { from }, before);
        return Ok(result?);
    }
    Ok(result?)
}

fn hard_link(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if NO_HARD_LINKS.get() {
        return Err(ErrorKind::Unsupported.into());
    }
    fs::hard_link(from, to)
}

/// Comes after a finished file with these contents was `moved` to `path`. An error means that it isn't
/// there.
fn finish(moved: Result<()>, path: &Path, data: &[u8]) -> Result<()> {
    moved.and_then(|()| sync_folder_of(path)).or_else(|error| {
        match read(path, data.len() as u64) {
            // The new file is in place already. Nobody should then be told that, for example,
            // their old password still works.
            Ok(found) if *found == *data => Ok(()),
            _ => Err(error),
        }
    })
}

/// So that a new or removed name survives a power cut. Windows has no such call for folders, and
/// some file systems refuse it, such as those of a network. Nothing more can be done there.
pub fn sync_folder_of(path: &Path) -> Result<()> {
    #[cfg(test)]
    if NO_FOLDER_SYNC.get() {
        return Err(std::io::Error::from(ErrorKind::PermissionDenied).into());
    }
    #[cfg(unix)]
    if let Some(folder) = path.parent() {
        let here = folder.as_os_str().is_empty();
        let folder = File::open(if here { Path::new(".") } else { folder })?;
        if let Err(error) = folder.sync_all()
            && !([libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP].map(Some))
                .contains(&error.raw_os_error())
        {
            return Err(error.into());
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Moves a finished file to `path`. What was there gets a name of its own first, so that nothing
/// is lost: see [`remove_old`]. An error means that the new file isn't there.
pub fn put_in_place(new: &Path, path: &Path) -> Result<()> {
    let data = read(new, u64::MAX)?;
    set_aside(path)?;
    finish(rename(new, path), path, &data)
}

/// Gives a file another name that nothing ever overwrites, before something new takes its place.
/// It isn't read, because it may be unreadable. It's fine if there is none.
pub fn set_aside(path: &Path) -> Result<()> {
    let old = new_old_name(path);
    match hard_link(path, &old) {
        // For a moment the file has both names, so that a crash never leaves it without this one.
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        // Some file systems can't do that. The file is also fine under the other name alone.
        Err(_) => rename(path, &old)?,
    }
    // Whoever put the file there may not have done this. It's no reason to stop if it fails,
    // because a damaged file is what the recovery code is for.
    let is_file = fs::symlink_metadata(&old)?.is_file();
    let mut options = File::options();
    // Windows only does this for files that are open for writing.
    options.read(true).write(cfg!(windows));
    if is_file && let Ok(file) = options.open(&old) {
        let _ = file.sync_all();
    }
    sync_folder_of(&old)
}

/// Like [`set_aside`], but the file is gone from `path` afterwards. That takes a single step, so that
/// nothing that comes there in the meantime is removed.
pub fn move_aside(path: &Path) -> Result<()> {
    rename(path, &new_old_name(path))?;
    sync_folder_of(path)
}

/// Removes everything that was set aside for this path. Tries all before it fails.
pub fn remove_old(path: &Path) -> Result<()> {
    let start = old_names(path);
    let folder = path.parent().unwrap_or(path);
    let mut result = Ok(());
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if !(entry.file_name().as_encoded_bytes()).starts_with(start.as_encoded_bytes()) {
            continue;
        }
        // Whatever was in the place of the file was set aside too. If that is a folder, it has nothing
        // that must go.
        if is_folder(&entry) {
            let _ = fs::remove_dir_all(entry.path());
        } else if let Err(error) = fs::remove_file(entry.path()) {
            result = Err(error.into());
        }
    }
    sync_folder_of(path)?;
    result
}

/// Whether a file was set aside for this path.
pub fn has_old(path: &Path) -> Result<bool> {
    let start = old_names(path);
    for entry in fs::read_dir(path.parent().unwrap_or(path))? {
        let entry = entry?;
        let is_old = (entry.file_name().as_encoded_bytes()).starts_with(start.as_encoded_bytes());
        if is_old && !is_folder(&entry) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_folder(entry: &DirEntry) -> bool {
    entry.file_type().is_ok_and(|kind| kind.is_dir())
}

fn new_old_name(path: &Path) -> PathBuf {
    let mut name = old_names(path);
    let random = u64::from_le_bytes(crypto::random_array());
    name.push(format!("{:012}-{random:016x}", now()));
    path.with_file_name(name)
}

/// How the names of old files start.
fn old_names(path: &Path) -> OsString {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".old-");
    name
}

fn write_and_read(path: &Path, data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    #[cfg(test)]
    if FULL_DISK.get() {
        return Err(std::io::Error::from(ErrorKind::StorageFull).into());
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    let written = read(path, data.len() as u64)?;
    if *written != *data {
        return Err(Error::Damaged("the disk didn't keep what was written"));
    }
    Ok(written)
}

#[cfg(test)]
type Act = Box<dyn FnOnce()>;

/// Files whose names end with this can be opened, but not read to the end.
#[cfg(test)]
pub const BAD_SECTOR: &str = "bad-sector";

#[cfg(test)]
thread_local! {
    static FULL_DISK: Cell<bool> = const { Cell::new(false) };
    static NO_FOLDER_SYNC: Cell<bool> = const { Cell::new(false) };
    static LOW_LIMITS: Cell<bool> = const { Cell::new(false) };
    static NO_HARD_LINKS: Cell<bool> = const { Cell::new(false) };
    static ONCE_READ: RefCell<Option<(PathBuf, Act)>> = const { RefCell::new(None) };
}

/// Something is broken for this thread until this is dropped.
#[cfg(test)]
pub struct Broken(&'static std::thread::LocalKey<Cell<bool>>);

/// No file can be replaced.
#[cfg(test)]
pub fn full_disk() -> Broken {
    FULL_DISK.set(true);
    Broken(&FULL_DISK)
}

/// The last step of each change fails, when the new file is in place already.
#[cfg(test)]
pub fn no_folder_sync() -> Broken {
    NO_FOLDER_SYNC.set(true);
    Broken(&NO_FOLDER_SYNC)
}

/// Like on some memory cards and folders of a network.
#[cfg(test)]
fn no_hard_links() -> Broken {
    NO_HARD_LINKS.set(true);
    Broken(&NO_HARD_LINKS)
}

/// Another program does something right after a file is read for the next time.
#[cfg(test)]
pub fn once_read(path: &Path, act: impl FnOnce() + 'static) {
    ONCE_READ.set(Some((path.to_owned(), Box::new(act))));
}

/// It puts something else in place of that file.
#[cfg(test)]
pub fn exchange_once_read(path: &Path, other: Vec<u8>) {
    let file = path.to_owned();
    once_read(path, move || fs::write(file, other).unwrap());
}

/// Every [`limit`] is 60 MiB lower, so that a full vault is quick to write.
#[cfg(test)]
pub fn low_limits() -> Broken {
    LOW_LIMITS.set(true);
    Broken(&LOW_LIMITS)
}

#[cfg(test)]
impl Drop for Broken {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// A named pipe, which makes whoever opens it wait for the other end.
#[cfg(all(test, unix))]
pub fn make_pipe(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the path is a string that ends with a zero, and lives until after the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_files() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        fs::write(folder.path().join("file.new"), "left over from a crash").unwrap();
        for contents in ["first", "second"] {
            replace(&path, contents.as_bytes()).unwrap();
            assert_eq!(**read(&path, 100).unwrap(), *contents.as_bytes());
        }
        let refused = replace_checked(&path, b"third", |written| {
            assert_eq!(written, b"third");
            Err(Error::WrongKey)
        });
        assert!(matches!(refused, Err(Error::WrongKey)));
        assert_eq!(**read(&path, 100).unwrap(), *b"second");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
        assert!(read(&path, 3).is_err());
        assert!(matches!(
            read(&folder.path().join("missing"), 3),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn a_new_file_never_replaces_another() {
        for has_links in [true, false] {
            let _broken = (!has_links).then(no_hard_links);
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("file");
            let refused = create_checked(&path, b"new", |_| Ok(fs::write(&path, "own")?));
            assert!(matches!(refused, Err(Error::Refused(_))));
            assert_eq!(fs::read(&path).unwrap(), b"own");
            assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);

            fs::remove_file(&path).unwrap();
            create_checked(&path, b"new", |_| Ok(())).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_save_counts_if_only_the_last_step_failed() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        let _broken = no_folder_sync();
        replace(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");

        let moved = folder.path().join("moved");
        put_in_place(&path, &moved).unwrap();
        assert_eq!(fs::read(&moved).unwrap(), b"new");
        // Here the old file can't be kept safely, so nothing has changed.
        fs::write(&path, "newer").unwrap();
        assert!(put_in_place(&path, &moved).is_err());
        assert_eq!(fs::read(&moved).unwrap(), b"new");
    }

    /// This folder is one of those that refuse it.
    #[cfg(target_os = "linux")]
    #[test]
    fn some_file_systems_cannot_sync_folders() {
        let path = Path::new("/proc/self/any");
        assert!(File::open("/proc/self").unwrap().sync_all().is_err());
        sync_folder_of(path).unwrap();
    }

    #[test]
    fn old_files_are_kept_until_they_are_removed() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        let new = folder.path().join("new");
        fs::write(folder.path().join("file.older"), "of someone else").unwrap();
        for contents in ["first", "second", "third"] {
            fs::write(&new, contents).unwrap();
            put_in_place(&new, &path).unwrap();
        }
        let contents = || {
            let entries = fs::read_dir(folder.path()).unwrap();
            let mut all: Vec<_> = entries
                .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
                .collect();
            all.sort();
            all
        };
        assert_eq!(contents(), ["first", "of someone else", "second", "third"]);
        assert!(has_old(&path).unwrap() && !has_old(&new).unwrap());
        // A folder was in the place of the file.
        fs::create_dir(folder.path().join("file.old-1")).unwrap();
        fs::write(folder.path().join("file.old-1/inside"), "fourth").unwrap();
        remove_old(&path).unwrap();
        assert!(!has_old(&path).unwrap());
        assert_eq!(contents(), ["of someone else", "third"]);
        assert_eq!(fs::read(&path).unwrap(), b"third");
    }

    /// An administrator can move everything, so this only tests something for others. The folder moves
    /// to another one, because Linux asks for more then, as macOS always does.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_nobody_may_write_in_can_be_renamed() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().unwrap();
        let [from, to] = ["one", "two"].map(|name| folder.path().join(name).join("it"));
        fs::create_dir_all(&from).unwrap();
        fs::create_dir(to.parent().unwrap()).unwrap();
        fs::set_permissions(&from, PermissionsExt::from_mode(0o500)).unwrap();
        rename(&from, &to).unwrap();
        assert!(!from.exists());
        let mode = fs::metadata(&to).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o500);
    }

    /// An administrator can remove everything, so this only tests something for others.
    #[cfg(unix)]
    #[test]
    fn a_file_that_stays_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        let stays = folder.path().join("file.old-1");
        fs::create_dir(&stays).unwrap();
        fs::write(stays.join("inside"), "").unwrap();
        fs::write(folder.path().join("file.old-2"), "").unwrap();
        fs::set_permissions(&stays, PermissionsExt::from_mode(0o500)).unwrap();
        remove_old(&path).unwrap();
        assert!(!folder.path().join("file.old-2").exists());
        // Only a folder may stay.
        fs::write(folder.path().join("file.old-3"), "").unwrap();
        fs::set_permissions(folder.path(), PermissionsExt::from_mode(0o500)).unwrap();
        let result = remove_old(&path);
        fs::set_permissions(folder.path(), PermissionsExt::from_mode(0o700)).unwrap();
        if stays.exists() {
            assert!(result.is_err());
            fs::set_permissions(&stays, PermissionsExt::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn a_folder_in_the_way_stops_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        let in_the_way = folder.path().join("file.new");
        for contents in ["first", "second"] {
            fs::create_dir(&in_the_way).unwrap();
            fs::write(in_the_way.join("inside"), "stays").unwrap();
            replace(&path, contents.as_bytes()).unwrap();
            assert_eq!(fs::read(&path).unwrap(), contents.as_bytes());
        }
        // Nobody knows whose folders these are, so they are still there.
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 3);
        assert!(!in_the_way.exists() && !has_old(&path).unwrap());
    }

    /// Windows doesn't even open one.
    #[test]
    fn a_folder_in_place_of_a_file_is_damage() {
        let folder = tempfile::tempdir().unwrap();
        assert!(matches!(open(folder.path()), Err(Error::Damaged(_))));
        let nothing = folder.path().join("nothing");
        assert!(matches!(open(&nothing), Err(Error::NotFound)));
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_not_waited_for() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("pipe");
        make_pipe(&path);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(read(&path, 10)));
        let result = receiver.recv_timeout(std::time::Duration::from_secs(2));
        assert!(matches!(result, Ok(Err(Error::Damaged(_)))));
    }
}
