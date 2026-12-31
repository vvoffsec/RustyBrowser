//! The versions of the browser on this computer, and which one to start. The browser downloads newer
//! ones into a folder of their own, see `docs/updates.md`. Both the browser and the small program that
//! starts it use this file.

use std::env::consts::EXE_SUFFIX;
use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rustybrowser_vault::data_folder;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// Tells a version that it was chosen. Without it, the browser first looks for a newer one.
pub const START: &str = "RUSTYBROWSER_START";
/// Where the program is that people open. A version from an update is somewhere else.
const PROGRAM: &str = "RUSTYBROWSER_PROGRAM";

/// This file is there once all others are.
pub const COMPLETE: &str = "complete";
/// This file is locked while the version runs, so that nobody removes it.
pub const IN_USE: &str = "in-use";
/// This file is locked while a window has already run for some time, so that new windows don't count as
/// starts that may fail.
pub const RUNS: &str = "runs";
/// This file is there once the version has run long enough to bring the next one.
pub const WORKED: &str = "worked";
/// Each of these files stands for one start that may have failed. All are removed once the version
/// has worked.
pub const TRIES: [&str; 3] = ["first-try", "second-try", "third-try"];

/// By then, a version that can't work has crashed.
pub const TIME_TO_CRASH: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    /// The one of this program.
    pub fn own() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("the version should be three numbers")
    }

    /// Only takes the one way to write it, so that a name for a file can't be anything else.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Option<Vec<u32>> = text.split('.').map(|part| part.parse().ok()).collect();
        let version = Self(parts?.try_into().ok()?);
        (version.to_string() == text).then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(formatter, "{major}.{minor}.{patch}")
    }
}

/// Where the browser puts newer versions of itself. It can always write there, wherever the browser
/// itself is.
pub fn folder() -> Option<PathBuf> {
    data_folder::local().map(|folder| folder.join("RustyBrowser").join("Versions"))
}

/// The browser in the folder of a version.
pub fn program(version: &Path) -> PathBuf {
    version.join(format!("rustybrowser{EXE_SUFFIX}"))
}

/// All versions in the folder, the newest first.
pub fn all(folder: &Path) -> Vec<Version> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut versions: Vec<_> = entries
        .filter_map(|entry| Version::parse(entry.file_name().to_str()?))
        .collect();
    versions.sort_unstable_by(|one, other| other.cmp(one));
    versions
}

/// Starts the newest version above the one of this program, and only returns if there is none that
/// can start.
pub fn start_newest() {
    let Some(folder) = folder() else { return };
    for version in all(&folder) {
        let place = folder.join(version.to_string());
        if version > Version::own() && may_start(&place) {
            // Says nothing if that fails. Unix ends this program for it if nobody reads the messages,
            // because the failed start has reset how it treats that.
            let _ = start(&place);
        }
    }
}

/// The program that people open. Nothing if they have opened a version from an update themselves.
pub fn start_program() -> Option<PathBuf> {
    if let Some(program) = std::env::var_os(PROGRAM) {
        return Some(program.into());
    }
    let own = std::env::current_exe().ok()?;
    let folder = own.parent()?;
    if folder.join(COMPLETE).exists() {
        return None;
    }
    let is_inside = folder.ends_with("files");
    let start = folder.with_file_name(format!("RustyBrowser{EXE_SUFFIX}"));
    // Nothing is around it if it wasn't installed.
    Some(if is_inside { start } else { own })
}

/// Puts the browser in this folder in the place of this program, and only returns if that fails.
pub fn start(version: &Path) -> io::Error {
    let mut command = Command::new(program(version));
    command.args(std::env::args_os().skip(1)).env(START, "1");
    if let Some(program) = start_program() {
        command.env(PROGRAM, program);
    }
    #[cfg(unix)]
    return std::os::unix::process::CommandExt::exec(&mut command);
    #[cfg(windows)]
    match command.spawn() {
        Ok(browser) => {
            // Otherwise it can't bring the window of one that already runs to the front.
            // SAFETY: always works.
            unsafe { AllowSetForegroundWindow(browser.id()) };
            std::process::exit(0)
        }
        Err(error) => error,
    }
}

/// Call this before each start. False if the version isn't complete, or has failed too often.
fn may_start(version: &Path) -> bool {
    // Neither another window that runs nor one that has just been opened is a reason to doubt it.
    let runs = is_locked(&version.join(RUNS));
    let is_starting = TRIES.into_iter().any(|name| {
        let time = version
            .join(name)
            .metadata()
            .and_then(|file| file.modified());
        time.is_ok_and(|time| time.elapsed().is_ok_and(|time| time < TIME_TO_CRASH))
    });
    // If the files can't be made, the starts can't be counted either.
    let is_new_try = |name| {
        !File::create_new(version.join(name)).is_err_and(|it| it.kind() == ErrorKind::AlreadyExists)
    };
    version.join(COMPLETE).exists() && (runs || is_starting || TRIES.into_iter().any(is_new_try))
}

/// Whether a running browser has locked this file.
pub fn is_locked(file: &Path) -> bool {
    File::open(file).is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
}

/// Whether this version is complete, and hasn't failed too often in a row. That can also happen to one
/// that has worked before, if its files were damaged.
pub fn is_usable(version: &Path) -> bool {
    let has = |name| version.join(name).exists();
    has(COMPLETE) && !TRIES.into_iter().all(has)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_given_up_after_three_starts() {
        let folder =
            std::env::temp_dir().join(format!("rustybrowser-starts-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        assert!(!may_start(&folder), "it isn't complete");
        File::create(folder.join(COMPLETE)).unwrap();
        // One that hangs has this lock too.
        let in_use = File::create(folder.join(IN_USE)).unwrap();
        in_use.lock_shared().unwrap();
        for name in TRIES {
            // Many windows at once are one try.
            for _ in 0..5 {
                assert!(may_start(&folder));
            }
            let file = File::options().write(true).open(folder.join(name)).unwrap();
            file.set_modified(std::time::SystemTime::now() - TIME_TO_CRASH)
                .unwrap();
        }
        assert!(!may_start(&folder) && !is_usable(&folder));

        let runs = File::create(folder.join(RUNS)).unwrap();
        runs.lock_shared().unwrap();
        assert!(may_start(&folder), "another window runs");
        drop(runs);
        assert!(!may_start(&folder));
        fs::remove_dir_all(folder).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_version_starts_from_a_folder_that_cant_be_changed() {
        use std::os::unix::fs::PermissionsExt;

        let folder = std::env::temp_dir().join(format!("rustybrowser-read-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        File::create(folder.join(COMPLETE)).unwrap();
        fs::set_permissions(&folder, PermissionsExt::from_mode(0o500)).unwrap();
        for _ in 0..5 {
            assert!(may_start(&folder));
        }
        // An administrator can make files there anyway.
        let has_tries = folder.join(TRIES[0]).exists();
        fs::set_permissions(&folder, PermissionsExt::from_mode(0o700)).unwrap();
        fs::remove_dir_all(folder).unwrap();
        // SAFETY: always works.
        assert_eq!(has_tries, unsafe { libc::geteuid() } == 0);
    }

    #[test]
    fn versions_are_written_in_one_way_only() {
        let parse = Version::parse;
        assert!(parse("0.10.0") > parse("0.9.9") && parse("1.0.0") > parse("0.10.0"));
        assert_eq!(parse("1.2.3").unwrap().to_string(), "1.2.3");
        for text in [
            "",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "+1.2.3",
            "1.2.3-a",
            "../1",
            "1.2.4294967296",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
