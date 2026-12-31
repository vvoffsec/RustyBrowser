//! Where programs keep what belongs to the person.

use std::path::PathBuf;

/// The local folder, and not the roaming one, which Windows copies to other computers at work.
#[cfg(windows)]
pub fn local() -> Option<PathBuf> {
    folder_from_environment("LOCALAPPDATA")
}

#[cfg(target_os = "macos")]
pub fn local() -> Option<PathBuf> {
    folder_from_environment("HOME").map(|home| home.join("Library/Application Support"))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn local() -> Option<PathBuf> {
    folder_from_environment("XDG_DATA_HOME")
        .or_else(|| folder_from_environment("HOME").map(|home| home.join(".local/share")))
}

fn folder_from_environment(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}
