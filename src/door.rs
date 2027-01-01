//! Lets a browser that is started again hand its address over to the one that already runs, such as
//! when the person clicks on a link in another program. Two at once would only disturb each other: one
//! alone can have the history and the vault.
//!
//! The one that runs waits at a connection with a name that nobody can guess, and writes the name into
//! a folder of the person. Whoever can read that can start programs as them anyway.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ipc_channel::ipc::{self, IpcOneShotServer, IpcSender};
use rustybrowser_vault::data_folder;
use serde::{Deserialize, Serialize};

use crate::versions::is_locked;

/// Locked by the browser that runs.
const LOCK: &str = "lock";
/// The process and the name of the connection.
const NAME: &str = "name";
/// How long a browser that has just started may need to open its door, or to answer.
const PATIENCE: Duration = Duration::from_secs(3);
const PAUSE: Duration = Duration::from_millis(50);
/// Until the next try after the name couldn't be written.
const LONG_PAUSE: Duration = Duration::from_secs(1);

/// What another browser has handed over.
#[derive(Deserialize, Serialize)]
pub struct Visit {
    /// An address, or something to search for. Without it, the person only wants to see a window.
    pub text: Option<String>,
    answer: IpcSender<()>,
}

impl Visit {
    /// Tells the other browser that it isn't needed. False if it has started by itself, because that
    /// took too long.
    pub fn accept(&self) -> bool {
        self.answer.send(()).is_ok()
    }
}

/// The browser that has this gets the addresses of all that start after it.
pub struct Door {
    folder: PathBuf,
    /// Empty once it's closed.
    lock: Arc<Mutex<Option<File>>>,
    waiting: Mutex<Option<JoinHandle<()>>>,
}

/// What a browser finds when it starts.
pub enum Found {
    /// No other one runs. There is no door if that fails, and then everything else still works.
    Nobody(Option<Door>),
    /// Another one has taken the address, so this one isn't needed.
    Somebody,
}

pub fn look(text: Option<&str>) -> Found {
    match data_folder::local() {
        Some(folder) => look_in(&folder.join("RustyBrowser").join("Door"), text, PATIENCE),
        None => Found::Nobody(None),
    }
}

fn look_in(folder: &Path, text: Option<&str>, patience: Duration) -> Found {
    if let Ok(door) = Door::new(folder) {
        return Found::Nobody(Some(door));
    }
    let start = Instant::now();
    while is_locked(&folder.join(LOCK)) && start.elapsed() < patience {
        // The name changes after each visit, so this one may be an old one.
        if hand_over(folder, text, patience).is_some() {
            return Found::Somebody;
        }
        thread::sleep(PAUSE);
    }
    // The other one has just closed, or it hangs.
    Found::Nobody(Door::new(folder).ok())
}

fn hand_over(folder: &Path, text: Option<&str>, patience: Duration) -> Option<()> {
    let file = fs::read_to_string(folder.join(NAME)).ok()?;
    let (process, name) = file.split_once('\n')?;
    let (answer, answered) = ipc::channel().ok()?;
    let door = IpcSender::connect(name.into()).ok()?;
    // Windows only lets the program that the person has just started bring a window to the front.
    #[cfg(windows)]
    // SAFETY: always works.
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
        AllowSetForegroundWindow(process.parse().ok()?);
    }
    #[cfg(not(windows))]
    let _ = process;
    let text = text.map(str::to_owned);
    door.send(Visit { text, answer }).ok()?;
    answered.try_recv_timeout(patience).ok()
}

impl Door {
    /// Fails if another browser has it.
    fn new(folder: &Path) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(folder)?;
        let lock = File::create(folder.join(LOCK))?;
        lock.try_lock()?;
        // One that crashed has left it behind.
        let _ = fs::remove_file(folder.join(NAME));
        Ok(Self {
            folder: folder.into(),
            lock: Arc::new(Mutex::new(Some(lock))),
            waiting: Mutex::default(),
        })
    }

    /// Calls `tell` from another thread with each visit.
    pub fn open(&self, tell: impl Fn(Visit) + Send + 'static) {
        let (folder, lock) = (self.folder.clone(), self.lock.clone());
        let waiting = thread::spawn(move || {
            let locked = || lock.lock().unwrap_or_else(PoisonError::into_inner);
            let mut has_failed = false;
            loop {
                // While this is locked, the door can't close.
                let file = locked();
                if file.is_none() {
                    return;
                }
                let server = match invite(&folder) {
                    Ok(server) => server,
                    // The disk may be full only for a while.
                    Err(error) => {
                        drop(file);
                        if !has_failed {
                            crate::app::log(&format!(
                                "Another browser can't hand over its address: {error}"
                            ));
                        }
                        has_failed = true;
                        thread::sleep(LONG_PAUSE);
                        continue;
                    }
                };
                drop(file);
                has_failed = false;
                let visit = server.accept();
                if locked().is_none() {
                    return;
                }
                match visit {
                    Ok((_, visit)) => tell(visit),
                    // Somebody came and said nothing that makes sense.
                    Err(_) => thread::sleep(PAUSE),
                }
            }
        });
        *self.waiting.lock().unwrap_or_else(PoisonError::into_inner) = Some(waiting);
    }

    /// From now on, others start by themselves.
    pub fn close(&self) {
        let mut lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let file = self.folder.join(NAME);
        let name = fs::read_to_string(&file);
        let _ = fs::remove_file(file);
        *lock = None;
        drop(lock);
        // A last visit ends the wait, which otherwise leaves its connection behind on the disk.
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waiting) = waiting.take()
            && let Ok(name) = name
            && let Some((_, name)) = name.split_once('\n')
            && let Ok((answer, _)) = ipc::channel()
            && let Ok(door) = IpcSender::connect(name.into())
            && door.send(Visit { text: None, answer }).is_ok()
        {
            let _ = waiting.join();
        }
    }
}

/// Makes a connection for the next visit, and tells others its name.
fn invite(folder: &Path) -> io::Result<IpcOneShotServer<Visit>> {
    let (server, name) = IpcOneShotServer::new()?;
    let new = folder.join("name.new");
    fs::write(&new, format!("{}\n{name}", std::process::id()))?;
    fs::rename(&new, folder.join(NAME))?;
    Ok(server)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    #[test]
    fn only_the_first_browser_gets_all_addresses() {
        let folder = std::env::temp_dir().join(format!("rustybrowser-door-{}", std::process::id()));
        let long = Duration::from_secs(60);
        let Found::Nobody(Some(first)) = look_in(&folder, None, long) else {
            panic!("somebody is there");
        };
        // This one comes before the door is open.
        let early = {
            let folder = folder.clone();
            thread::spawn(move || look_in(&folder, Some("early"), long))
        };
        // At first, its name can't be written.
        let in_the_way = folder.join("name.new");
        fs::create_dir(&in_the_way).unwrap();
        let (sender, visits) = channel();
        first.open(move |visit| {
            assert!(visit.accept());
            sender.send(visit.text).unwrap();
        });
        thread::sleep(2 * PAUSE);
        fs::remove_dir(in_the_way).unwrap();
        let next = || visits.recv_timeout(long).unwrap();
        assert_eq!(next().as_deref(), Some("early"));
        assert!(matches!(early.join().unwrap(), Found::Somebody));
        for text in [Some("https://example.com/"), None, Some("two words")] {
            assert!(matches!(look_in(&folder, text, long), Found::Somebody));
            assert_eq!(next().as_deref(), text);
        }

        // One that hangs or closes doesn't keep others from starting.
        first.close();
        let Found::Nobody(Some(second)) = look_in(&folder, None, long) else {
            panic!("the first one still counts");
        };
        let start = Instant::now();
        let late = look_in(&folder, None, Duration::from_millis(200));
        assert!(matches!(late, Found::Nobody(None)) && start.elapsed() < long);
        drop(second);
        let _ = fs::remove_dir_all(folder);
    }
}
