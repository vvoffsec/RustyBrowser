//! The macOS sandbox: a small environment, and a Seatbelt profile that denies by default.
//!
//! Servo finds the browser by looking up a Mach service with a random name, which is the token on
//! the command line. The profile allows looking up that one name and the system's font services.

use std::error::Error;
use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use super::environment;

/// Environment variables a content process may see, besides those for the language.
const ALLOWED_ENVIRONMENT: &[&str] = &[
    "HOME",
    "RUST_BACKTRACE",
    "RUST_LOG",
    super::MOTION,
    "TZ",
    // The user's text encoding. Without it, the system tries to read it from a file.
    "__CF_USER_TEXT_ENCODING",
];

/// The fixed part of the profile. Paths are given with symbolic links resolved.
const PROFILE: &str = r#"
(version 1)
(deny default)

; The default doesn't cover these.
(deny distributed-notification-post file-map-executable iokit-get-properties nvram* process-info*)

(allow signal (target self))
(allow process-info-pidinfo process-info-setcontrol (target self))

; Parts of macOS itself, which are the same on every Mac. This includes its fonts.
(allow file-read* file-map-executable
    (subpath "/System/Library")
    (subpath "/usr/lib"))
(allow file-read*
    (subpath "/usr/share")
    (subpath "/Library/Fonts"))

; Time zones.
(allow file-read*
    (subpath "/private/var/db/timezone")
    (literal "/private/etc/localtime"))

; Folders on the way to the ones above. This allows seeing that they exist, not listing them.
(allow file-read-metadata
    (literal "/")
    (literal "/Library")
    (literal "/System")
    (literal "/etc")
    (literal "/private")
    (literal "/private/etc")
    (literal "/private/var")
    (literal "/private/var/db")
    (literal "/usr")
    (literal "/var"))

(allow file-read-data
    (literal "/dev/random")
    (literal "/dev/urandom"))

(allow mach-lookup
    (global-name "com.apple.FontObjectsServer")
    (global-name "com.apple.fonts"))

; The processor, memory and macOS version. Names are listed one by one because others reveal the
; programs that are running, with their environment.
(allow sysctl-read
    (sysctl-name "hw.activecpu")
    (sysctl-name "hw.byteorder")
    (sysctl-name "hw.cachelinesize")
    (sysctl-name "hw.cachelinesize_compat")
    (sysctl-name "hw.cpufamily")
    (sysctl-name "hw.cpusubtype")
    (sysctl-name "hw.cputype")
    (sysctl-name "hw.l1dcachesize")
    (sysctl-name "hw.l1icachesize")
    (sysctl-name "hw.l2cachesize")
    (sysctl-name "hw.l3cachesize")
    (sysctl-name "hw.logicalcpu")
    (sysctl-name "hw.logicalcpu_max")
    (sysctl-name "hw.machine")
    (sysctl-name "hw.memsize")
    (sysctl-name "hw.ncpu")
    (sysctl-name "hw.nperflevels")
    (sysctl-name "hw.pagesize")
    (sysctl-name "hw.pagesize_compat")
    (sysctl-name "hw.physicalcpu")
    (sysctl-name "hw.physicalcpu_max")
    (sysctl-name "kern.osproductversion")
    (sysctl-name "kern.osrelease")
    (sysctl-name "kern.ostype")
    (sysctl-name "kern.osversion")
    (sysctl-name "kern.usrstack64")
    (sysctl-name "kern.version")
    (sysctl-name "sysctl.proc_cputype")
    (sysctl-name "sysctl.proc_translated")
    (sysctl-name-prefix "hw.optional.")
    (sysctl-name-prefix "hw.perflevel")
    (sysctl-name-prefix "machdep.cpu."))
"#;

// Part of the system library. Apple marks these functions as deprecated without offering another
// way to do this, and other browsers depend on them too.
unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(error: *mut c_char);
}

/// Called in the browser process at startup, before it starts any thread. Every supported macOS
/// version has Seatbelt, and a content process that can't enter the sandbox doesn't start.
pub fn check() -> Result<(), Box<dyn Error>> {
    environment::forget_marker();
    Ok(())
}

/// Called in a content process before anything else. The token names the channel to the browser.
pub fn enter(token: &str) -> Result<(), Box<dyn Error>> {
    environment::clean(ALLOWED_ENVIRONMENT)?;

    let own_fonts = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Fonts"))
        // Seatbelt compares real paths. If the folder doesn't exist, no rule is needed.
        .and_then(|folder| folder.canonicalize().ok());
    let profile = CString::new(profile(token, own_fonts.as_deref())?)?;

    let mut error = null_mut();
    // SAFETY: the profile is a C string that outlives the call, and `error` can hold a pointer.
    // On failure the system stores a message there, which is copied before it is freed.
    unsafe {
        if sandbox_init(profile.as_ptr(), 0, &mut error) != 0 {
            let mut reason = String::from("unknown error");
            if !error.is_null() {
                reason = CStr::from_ptr(error).to_string_lossy().into_owned();
                sandbox_free_error(error);
            }
            return Err(format!("could not enter the sandbox: {reason}").into());
        }
    }
    Ok(())
}

fn profile(token: &str, own_fonts: Option<&Path>) -> Result<String, Box<dyn Error>> {
    // The profile is a small program, so nothing unexpected may end up in it.
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
    if token.is_empty() || !token.chars().all(is_name) {
        return Err("the token is not a service name".into());
    }
    let mut profile = format!("{PROFILE}(allow mach-lookup (global-name \"{token}\"))\n");

    if let Some(folder) = own_fonts.and_then(Path::to_str) {
        let folder = folder.replace('\\', "\\\\").replace('"', "\\\"");
        profile += &format!("(allow file-read* (subpath \"{folder}\"))\n");
    }
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::profile;

    #[test]
    fn a_token_or_folder_cannot_add_rules() {
        for token in ["", "a\"))(allow default", "a b", "a\\"] {
            assert!(profile(token, None).is_err(), "{token}");
        }
        let rules = profile("a.b-1", Some(Path::new("/a\"))(allow default"))).unwrap();
        assert!(rules.ends_with("(subpath \"/a\\\"))(allow default\"))\n"));
    }
}
