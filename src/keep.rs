//! Files that belong to the person, encrypted with a key that the system keeps for their account.
//!
//! A copy of the disk or a backup says nothing without that key. Programs that run as the person can
//! ask the system for it too, so what needs more than that belongs in the vault.
//!
//! The encryption is AES-256, which quantum computers don't break. How the key itself is encrypted is
//! up to the system. That can be weaker: KWallet can use GPG, a Windows domain keeps a way to restore
//! keys with RSA, and the file of the macOS keychain uses 3DES.

use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use rustybrowser_vault::data_folder;
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
#[path = "keep/linux.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "keep/macos.rs"]
mod system;
#[cfg(windows)]
#[path = "keep/windows.rs"]
mod system;

pub const KEY_LENGTH: usize = 32;
type Key = Zeroizing<[u8; KEY_LENGTH]>;

/// Far more than there can be. A damaged file can say anything.
const LARGEST: u64 = 256 * 1024 * 1024;
/// How many files with other keys are kept for each name.
const MOST_OLD: usize = 9;

/// One file for each of these.
const NAMES: [&str; 5] = ["history", "bookmarks", "tabs", "settings", "folders"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Name {
    History,
    Bookmarks,
    Tabs,
    Settings,
    Folders,
}

/// What was in the files.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    /// For each file, as they were added.
    pub pieces: [Vec<Vec<u8>>; NAMES.len()],
    /// There were settings, but they don't open.
    pub has_lost_settings: bool,
}

enum Order {
    /// The system has answered.
    Open(Result<Key, String>),
    Add(Name, Vec<u8>),
    Replace(Name, Vec<u8>),
    Forget,
    End,
}

/// Writes the files on a thread of its own, because the disk and the system can take their time.
pub struct Keeper {
    orders: Sender<Order>,
    done: Receiver<()>,
}

impl Keeper {
    /// Calls `tell` with what is there. If the system can't keep a key or another browser has the
    /// files, it says why, and nothing is kept.
    ///
    /// Calls `report` with each file and whether that is now as it was told. If it isn't, only
    /// replacing the whole file helps, or forgetting it again.
    pub fn start(
        tell: impl FnOnce(Result<Found, String>) + Send + 'static,
        report: impl Fn(Name, bool) + Send + 'static,
    ) -> Self {
        let folder = data_folder::local().map(|it| it.join("RustyBrowser").join("Places"));
        Self::start_in(folder, system::key, tell, report)
    }

    /// Neither reads nor writes anything.
    pub fn nobody() -> Self {
        let ((orders, _), (_, done)) = (channel(), channel());
        Self { orders, done }
    }

    pub(crate) fn start_in(
        folder: Option<PathBuf>,
        ask: impl FnOnce(&Path) -> Result<Key, String> + Send + 'static,
        tell: impl FnOnce(Result<Found, String>) + Send + 'static,
        report: impl Fn(Name, bool) + Send + 'static,
    ) -> Self {
        let (orders, new_orders) = channel();
        let (is_done, done) = channel();
        let sender = orders.clone();
        thread::spawn(move || {
            let Some(folder) = folder else {
                return tell(Err("there is no folder for it".into()));
            };
            match lock(&folder, 50) {
                Ok(_lock) => {
                    let place = folder.clone();
                    // The person can take long to answer the system, and forget something meanwhile.
                    thread::spawn(move || sender.send(Order::Open(ask(&place))));
                    carry_out(&folder, new_orders, tell, report);
                }
                Err(error) => {
                    tell(Err(error.to_string()));
                    only_forget(&folder, new_orders, report);
                }
            }
            let _ = is_done.send(());
        });
        Self { orders, done }
    }

    pub fn add(&self, name: Name, piece: Vec<u8>) {
        let _ = self.orders.send(Order::Add(name, piece));
    }

    /// All that was in the file before is gone.
    pub fn replace(&self, name: Name, all: Vec<u8>) {
        let _ = self.orders.send(Order::Replace(name, all));
    }

    /// Deletes the history and the tabs, also those that were written with other keys, and also if the
    /// system doesn't give the key.
    pub fn forget(&self) {
        let _ = self.orders.send(Order::Forget);
    }

    /// Waits until all is written.
    pub fn finish(&self) {
        let _ = self.orders.send(Order::End);
        let _ = self.done.recv_timeout(Duration::from_secs(3));
    }
}

/// What the browser deletes when the person wants it to forget everything.
pub const FORGOTTEN: [Name; 2] = [Name::History, Name::Tabs];

/// Another browser has the files. Once that has ended, they can still be deleted.
fn only_forget(folder: &Path, orders: Receiver<Order>, report: impl Fn(Name, bool)) {
    for order in orders {
        match order {
            Order::Forget => {
                let lock = lock(folder, 1);
                for name in FORGOTTEN {
                    let path = folder.join(NAMES[name as usize]);
                    report(name, lock.is_ok() && delete(&path).is_ok());
                }
            }
            Order::End => break,
            _ => {}
        }
    }
}

/// Does what it's told until the browser ends. Only for whoever has the lock.
fn carry_out(
    folder: &Path,
    orders: Receiver<Order>,
    tell: impl FnOnce(Result<Found, String>),
    report: impl Fn(Name, bool),
) {
    let report = |name, result: io::Result<()>| {
        if let Err(error) = &result {
            crate::app::log(&format!("Couldn't write what the browser keeps: {error}"));
        }
        report(name, result.is_ok());
    };
    let mut tell = Some(tell);
    let mut files = None;
    // The last try to write or delete these has failed, and then what other keys have written has to
    // go, too. Both can be known before there is a key.
    let mut has_failed = [false; NAMES.len()];
    let mut has_old = has_failed;
    for order in orders {
        match (order, &mut files) {
            (Order::Open(key), _) => {
                let opened = key.and_then(|key| open(folder, &key));
                let found = opened.map(|(opened, found)| {
                    files = Some(opened);
                    found
                });
                if let Some(tell) = tell.take() {
                    tell(found);
                }
            }
            (Order::Add(name, piece), Some(files)) => {
                let has_failed = &mut has_failed[name as usize];
                // Otherwise it only comes with the whole file.
                if !*has_failed {
                    let result = again(|| files[name as usize].add(&piece));
                    *has_failed = result.is_err();
                    if *has_failed {
                        report(name, result);
                    }
                }
            }
            (Order::Replace(name, all), Some(files)) => {
                let index = name as usize;
                let mut write = || {
                    files[index].replace(&all)?;
                    if has_old[index] {
                        remove(old(&files[index].path))?;
                    }
                    Ok(())
                };
                let result = if has_failed[index] {
                    write()
                } else {
                    again(write)
                };
                has_failed[index] = result.is_err();
                has_old[index] &= result.is_err();
                report(name, result);
            }
            (Order::Add(..) | Order::Replace(..), None) => {}
            (Order::Forget, files) => {
                // One that can't be deleted doesn't keep the other.
                for name in FORGOTTEN {
                    let result = again(|| delete(&folder.join(NAMES[name as usize])));
                    if let Some(files) = files {
                        let file = &mut files[name as usize];
                        (file.count, file.length) = (0, 0);
                    }
                    has_failed[name as usize] = result.is_err();
                    has_old[name as usize] = result.is_err();
                    report(name, result);
                }
            }
            (Order::End, _) => break,
        }
    }
}

/// Does it once more after an error, because other programs, such as those that look for viruses, can
/// hold a file for a moment.
fn again(mut write: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for pause in [50, 200, 500] {
        if write().is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(pause));
    }
    write()
}

fn open(folder: &Path, key: &Key) -> Result<([Kept; NAMES.len()], Found), String> {
    let mut found = Found::default();
    let mut files = NAMES.map(|name| Kept::new(folder, name, key));
    for (file, pieces) in files.iter_mut().zip(&mut found.pieces) {
        // Without the old contents, the next ones would take their place.
        *pieces = file.read().map_err(|error| error.to_string())?;
    }
    found.has_lost_settings = files[Name::Settings as usize].is_lost;
    Ok((files, found))
}

/// The files with this name that were written with other keys.
fn old(path: &Path) -> impl Iterator<Item = PathBuf> {
    // One more, so that two files can always change places.
    (1..=MOST_OLD + 1).map(|number| path.with_extension(format!("old{number}")))
}

/// Deletes a file, and the old ones with its name.
fn delete(path: &Path) -> io::Result<()> {
    remove(old(path).chain([path.to_owned(), path.with_extension("new")]))
}

/// Those that aren't there are fine.
fn remove(paths: impl Iterator<Item = PathBuf>) -> io::Result<()> {
    let deleted = paths.map(|path| match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    });
    // All are tried before the first error counts.
    deleted.collect::<Vec<_>>().into_iter().collect()
}

/// Only one browser at a time can write there. One that starts again after an update waits for the
/// other to end.
fn lock(folder: &Path, tries: usize) -> io::Result<File> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)?;
    let file = private().open(folder.join("lock"))?;
    for _ in 0..tries {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(100)),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Err(io::Error::other("another RustyBrowser is open"))
}

/// A file that only the person can open.
fn private() -> fs::OpenOptions {
    let mut options = File::options();
    options.write(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn new_key() -> Result<Key, String> {
    let mut key = Key::default();
    aws_lc_rs::rand::fill(&mut *key).map_err(|_| "there are no random numbers")?;
    Ok(key)
}

/// What is in a file, or nothing if there is none.
fn read_all(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(file) => file.take(LARGEST).read_to_end(&mut bytes)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    Ok(bytes)
}

/// A file with encrypted pieces, one after the other: its length, a number that is used once, and the
/// piece.
struct Kept {
    path: PathBuf,
    key: RandomizedNonceKey,
    /// How many pieces there are. Each has its place, and is no good anywhere else.
    count: u64,
    /// How long the file is up to there. What comes after that isn't whole, and goes with the next piece.
    length: u64,
    /// Something was there, but nothing of it opens. That stays so until something new is written.
    is_lost: bool,
}

impl Kept {
    fn new(folder: &Path, name: &str, key: &Key) -> Self {
        Self {
            path: folder.join(name),
            key: RandomizedNonceKey::new(&AES_256_GCM, &**key).expect("the key has this length"),
            count: 0,
            length: 0,
            is_lost: false,
        }
    }

    fn about(&self, place: u64) -> Aad<Vec<u8>> {
        let name = self.path.file_name().unwrap_or_default();
        Aad::from([name.as_encoded_bytes(), b" ", &place.to_le_bytes()].concat())
    }

    /// Reads all pieces up to the first that isn't whole, such as after a power cut.
    ///
    /// If none of them opens, the system has given another key, for example because the person signed
    /// in to another desktop. The file then makes room for a new one, and comes back with its key.
    fn read(&mut self) -> io::Result<Vec<Vec<u8>>> {
        let bytes = read_all(&self.path)?;
        let was_there = self.path.exists() || old(&self.path).any(|path| path.exists());
        let (mut pieces, mut length) = self.open(&bytes);
        if pieces.is_empty() {
            let mut own = None;
            for path in old(&self.path) {
                let (old, end) = self.open(&read_all(&path)?);
                if !old.is_empty() {
                    (pieces, length) = (old, end);
                    own = Some(path);
                    break;
                }
            }
            if !bytes.is_empty() {
                let mut free = old(&self.path).filter(|path| !path.exists());
                let first = free.next();
                let has_room = own.is_some() || free.next().is_some();
                let first = first.filter(|_| has_room);
                let first =
                    first.ok_or_else(|| io::Error::other("too many old files are there"))?;
                fs::rename(&self.path, first)?;
            }
            if let Some(own) = own {
                fs::rename(own, &self.path)?;
            }
        }
        self.count = pieces.len() as u64;
        self.length = length as u64;
        self.is_lost = was_there && pieces.is_empty();
        Ok(pieces)
    }

    /// The pieces, and where they end.
    fn open(&self, bytes: &[u8]) -> (Vec<Vec<u8>>, usize) {
        let mut pieces = Vec::new();
        let mut rest = bytes;
        while let Some((piece, after)) = self.open_first(rest, pieces.len() as u64) {
            pieces.push(piece);
            rest = after;
        }
        (pieces, bytes.len() - rest.len())
    }

    fn open_first<'a>(&self, bytes: &'a [u8], place: u64) -> Option<(Vec<u8>, &'a [u8])> {
        let (length, rest) = bytes.split_first_chunk()?;
        let (piece, after) = rest.split_at_checked(u32::from_le_bytes(*length) as usize)?;
        let (nonce, piece) = piece.split_first_chunk::<NONCE_LEN>()?;
        let mut piece = piece.to_vec();
        let nonce = Nonce::assume_unique_for_key(*nonce);
        let opened = self.key.open_in_place(nonce, self.about(place), &mut piece);
        let length = opened.ok()?.len();
        piece.truncate(length);
        Some((piece, after))
    }

    fn seal(&self, piece: &[u8], place: u64) -> io::Result<Vec<u8>> {
        let mut sealed = piece.to_vec();
        let nonce = self
            .key
            .seal_in_place_append_tag(self.about(place), &mut sealed)
            .map_err(io::Error::other)?;
        let length = u32::try_from(NONCE_LEN + sealed.len()).map_err(io::Error::other)?;
        Ok([&length.to_le_bytes(), &nonce.as_ref()[..], &sealed].concat())
    }

    fn add(&mut self, piece: &[u8]) -> io::Result<()> {
        let sealed = self.seal(piece, self.count)?;
        let mut file = private().open(&self.path)?;
        file.set_len(self.length)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(&sealed)?;
        self.length += sealed.len() as u64;
        self.count += 1;
        Ok(())
    }

    /// Either the old or the new contents are there, also after a power cut.
    fn replace(&mut self, all: &[u8]) -> io::Result<()> {
        let sealed = self.seal(all, 0)?;
        let new = self.path.with_extension("new");
        let write = || {
            let mut file = private().truncate(true).open(&new)?;
            file.write_all(&sealed)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&new, &self.path)
        };
        if let Err(error) = write() {
            // It would only take space, and there may be none left.
            let _ = fs::remove_file(&new);
            return Err(error);
        }
        self.count = 1;
        self.length = sealed.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(folder: &Path, name: &str, key: u8) -> Kept {
        Kept::new(folder, name, &Zeroizing::new([key; KEY_LENGTH]))
    }

    #[test]
    fn files_can_only_be_read_with_the_key() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let mut file = kept(folder, "history", 1);
        assert!(file.read().unwrap().is_empty());
        for piece in ["https://one.test", "https://two.test"] {
            file.add(piece.as_bytes()).unwrap();
        }
        let bytes = fs::read(&file.path).unwrap();
        assert!(!bytes.windows(3).any(|part| part == b"one"));
        let pieces = |name, key| kept(folder, name, key).read().unwrap();
        assert_eq!(
            pieces("history", 1),
            [b"https://one.test", b"https://two.test"]
        );
        assert!(pieces("history", 2).is_empty());
        // It's back with its key.
        assert_eq!(pieces("history", 1).len(), 2);
        // Nor as another file, or in another order.
        fs::write(folder.join("bookmarks"), &bytes).unwrap();
        assert!(pieces("bookmarks", 1).is_empty());
        let (one, two) = bytes.split_at(bytes.len() / 2);
        fs::write(&file.path, [two, one].concat()).unwrap();
        assert!(pieces("history", 1).is_empty());
    }

    #[test]
    fn another_key_leaves_the_files_of_the_first() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        for key in 1..=3 {
            let mut file = kept(folder, "bookmarks", key);
            assert!(file.read().unwrap().is_empty());
            file.add(&[key]).unwrap();
        }
        // One of them writes everything anew.
        let mut file = kept(folder, "bookmarks", 2);
        assert_eq!(file.read().unwrap(), [[2]]);
        file.replace(b"all").unwrap();
        for (key, piece) in [(1, &[1][..]), (3, &[3]), (2, b"all")] {
            assert_eq!(kept(folder, "bookmarks", key).read().unwrap(), [piece]);
        }

        for key in 4..=MOST_OLD as u8 + 1 {
            let mut file = kept(folder, "bookmarks", key);
            assert!(file.read().unwrap().is_empty());
            file.add(&[key]).unwrap();
        }
        // Nothing is lost when there's no room any more.
        assert!(kept(folder, "bookmarks", 99).read().is_err());
        assert_eq!(kept(folder, "bookmarks", 2).read().unwrap(), [b"all"]);
    }

    type Told = Receiver<Result<Found, String>>;

    /// Also gives what the keeper tells and reports.
    fn start(
        folder: &Path,
        ask: fn(&Path) -> Result<Key, String>,
    ) -> (Keeper, Told, Receiver<(Name, bool)>) {
        let (tell, told) = channel();
        let (report, reports) = channel();
        let keeper = Keeper::start_in(
            Some(folder.into()),
            ask,
            move |found| {
                let _ = tell.send(found);
            },
            move |name, is_right| {
                let _ = report.send((name, is_right));
            },
        );
        (keeper, told, reports)
    }

    #[test]
    fn everything_can_be_forgotten_without_the_key() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let write = || {
            for name in ["history", "history.old1", "tabs", "tabs.old10", "bookmarks"] {
                fs::write(folder.join(name), "something").unwrap();
            }
        };
        let left = || {
            let files = fs::read_dir(folder).unwrap();
            let names = files.map(|it| it.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<_> = names.filter(|name| name != "lock").collect();
            names.sort();
            names
        };
        // The person has closed the question of the system.
        write();
        let (keeper, told, _) = start(folder, |_| Err("no".into()));
        assert_eq!(told.recv().unwrap(), Err("no".into()));
        assert_eq!(left().len(), 5);
        keeper.forget();
        keeper.finish();
        assert_eq!(left(), ["bookmarks"]);
        // It's still there when the browser ends.
        write();
        let (keeper, told, _) = start(folder, |_| {
            loop {
                thread::park();
            }
        });
        keeper.forget();
        keeper.finish();
        assert!(told.try_recv().is_err());
        assert_eq!(left(), ["bookmarks"]);
        // Another browser uses the files, and then it ends.
        write();
        let other = lock(folder, 1).unwrap();
        let (keeper, told, reports) = start(folder, |_| Ok(Zeroizing::new([1; KEY_LENGTH])));
        assert!(told.recv().unwrap().is_err());
        keeper.forget();
        let both = |is_right| FORGOTTEN.map(|name| (name, is_right));
        assert_eq!([(); 2].map(|()| reports.recv().unwrap()), both(false));
        assert_eq!(left().len(), 5);
        drop(other);
        keeper.forget();
        assert_eq!([(); 2].map(|()| reports.recv().unwrap()), both(true));
        assert_eq!(left(), ["bookmarks"]);
    }

    #[test]
    fn what_comes_after_forgetting_is_kept() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        kept(folder, "history", 1).add(b"one").unwrap();
        let ask = |_: &Path| Ok(Zeroizing::new([1; KEY_LENGTH]));
        let (keeper, told, reports) = start(folder, ask);
        assert_eq!(told.recv().unwrap().unwrap().pieces[0], [b"one"]);
        keeper.forget();
        keeper.add(Name::History, b"two".into());
        assert_eq!(reports.recv().unwrap(), (Name::History, true));
        assert_eq!(reports.recv().unwrap(), (Name::Tabs, true));
        keeper.finish();
        assert_eq!(kept(folder, "history", 1).read().unwrap(), [b"two"]);

        // One from another key can't go while the system still asks for the key, and then it can.
        let old = folder.join("history.old1");
        fs::create_dir(&old).unwrap();
        let (keeper, told, reports) = start(folder, |folder| {
            while folder.join("history.old1").is_dir() {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(Zeroizing::new([1; KEY_LENGTH]))
        });
        keeper.forget();
        assert_eq!(reports.recv().unwrap(), (Name::History, false));
        assert_eq!(reports.recv().unwrap(), (Name::Tabs, true));
        fs::remove_dir(&old).unwrap();
        assert!(told.recv().unwrap().is_ok());
        fs::write(&old, "something").unwrap();
        keeper.add(Name::History, b"only with the whole file".into());
        keeper.replace(Name::History, b"three".into());
        assert_eq!(reports.recv().unwrap(), (Name::History, true));
        assert!(!old.exists());
        keeper.add(Name::History, b"four".into());
        keeper.finish();
        let pieces = kept(folder, "history", 1).read().unwrap();
        assert_eq!(pieces, [&b"three"[..], b"four"]);
    }

    #[test]
    fn a_damaged_end_loses_only_the_end() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let mut file = kept(folder, "history", 1);
        file.add(b"one").unwrap();
        file.add(b"two").unwrap();
        let bytes = fs::read(&file.path).unwrap();
        for length in [bytes.len() - 1, bytes.len() / 2 + 2] {
            fs::write(&file.path, &bytes[..length]).unwrap();
            let mut file = kept(folder, "history", 1);
            assert_eq!(file.read().unwrap(), [b"one"]);
            file.add(b"three").unwrap();
            let pieces = kept(folder, "history", 1).read().unwrap();
            assert_eq!(pieces, [&b"one"[..], b"three"]);
            file.replace(b"all").unwrap();
            file.add(b"four").unwrap();
            let pieces = kept(folder, "history", 1).read().unwrap();
            assert_eq!(pieces, [&b"all"[..], b"four"]);
        }
    }

    /// Only where the system can keep a key: GitHub's machines and the person's own.
    #[test]
    #[ignore = "asks the system for a key"]
    fn the_system_keeps_the_key() {
        let folder = tempfile::tempdir().unwrap();
        let key = system::key(folder.path()).unwrap();
        assert_ne!(*key, [0; KEY_LENGTH]);
        assert_eq!(system::key(folder.path()).unwrap(), key);
        // A key that is damaged makes room for another one.
        #[cfg(windows)]
        {
            let path = folder.path().join("key");
            for damaged in [vec![], vec![0; 200]] {
                fs::write(&path, damaged).unwrap();
                let new = system::key(folder.path()).unwrap();
                assert_ne!(new, key);
                assert_eq!(system::key(folder.path()).unwrap(), new);
            }
            assert!(path.with_extension("old2").exists());
        }
        // Without a keychain, it says so and asks nothing.
        #[cfg(target_os = "macos")]
        {
            // SAFETY: this test runs alone.
            unsafe { std::env::set_var("HOME", folder.path()) };
            assert!(system::key(folder.path()).is_err());
        }
    }
}
