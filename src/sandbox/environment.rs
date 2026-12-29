//! Keeps passwords and access keys in environment variables away from content processes, and
//! files that the browser has open.

use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Set once the environment has been cleaned, so that the process restarts only once.
const CLEAN_MARKER: &str = "RUSTYBROWSER_CLEAN_ENVIRONMENT";

/// Called in the browser process, before it starts any thread. Content processes only restart if
/// they don't get the marker from the browser.
pub fn forget_marker() {
    // SAFETY: no other thread can use the environment at the same time.
    unsafe { std::env::remove_var(CLEAN_MARKER) };
}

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
    close_files_on_restart()?;
    // `exec` returns only if it fails.
    Err(Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .env_clear()
        .envs(kept)
        .env(CLEAN_MARKER, "1")
        .exec())
}

/// Leaves only the standard input, output and error open. The browser may have opened files through
/// a library that doesn't keep them out of new processes.
#[cfg(target_os = "linux")]
fn close_files_on_restart() -> io::Result<()> {
    // SAFETY: the call takes no pointers, and only changes what happens when the process restarts.
    let result = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "macos")]
fn close_files_on_restart() -> io::Result<()> {
    // SAFETY: the calls take no pointers, and only change what happens when the process restarts.
    // They fail for numbers that aren't in use, which is fine.
    unsafe {
        for file in 3..libc::getdtablesize() {
            libc::fcntl(file, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    Ok(())
}
