//! Keeps passwords and access keys in environment variables away from content processes.

use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Set once the environment has been cleaned, so that the process restarts only once.
const CLEAN_MARKER: &str = "RUSTYBROWSER_CLEAN_ENVIRONMENT";

/// Restarts the process with only the allowed variables, and those for the language. Removing
/// variables from a running process would leave their values in its memory.
pub fn clean(allowed: &[&str]) -> io::Result<()> {
    if std::env::var_os(CLEAN_MARKER).is_some() {
        return Ok(());
    }
    let kept = std::env::vars_os().filter(|(name, _)| {
        name.to_str().is_some_and(|name| {
            allowed.contains(&name) || name == "LANG" || name.starts_with("LC_")
        })
    });
    let kept: Vec<(OsString, OsString)> = kept.collect();
    // `exec` returns only if it fails.
    Err(Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .env_clear()
        .envs(kept)
        .env(CLEAN_MARKER, "1")
        .exec())
}
