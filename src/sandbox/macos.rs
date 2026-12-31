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

/// Only for decoder processes, which run the video and sound decoders of macOS. They load and use
/// them once before they enter the sandbox, but each new video may look these services up again.
/// Chrome and Firefox allow all of them for the same decoders. The graphics chip isn't allowed.
const DECODER_RULES: &str = r#"
; Decodes H.264 in a process of macOS, which it starts for this one and which has a sandbox from
; Apple. It takes packets and gives pictures back. Hacked code here could ask it for all that it can
; do, which is more than H.264 and includes the decoder in the graphics chip.
(allow mach-lookup (xpc-service-name "com.apple.coremedia.videodecoder"))

; Checks Apple's signature on the H.264 decoder. Without it, no decoder starts.
(allow mach-lookup (global-name "com.apple.trustd.agent"))

; Lists the parts of macOS that handle sound, and the AAC decoder is one of them.
(allow mach-lookup (global-name "com.apple.audio.AudioComponentRegistrar"))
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

/// The first part of [`enter`], for a process that has something to do before the rest.
pub fn clean_environment() -> std::io::Result<()> {
    environment::clean(ALLOWED_ENVIRONMENT)
}

/// Called in a content process before anything else. The token names the channel to the browser.
pub fn enter(token: &str) -> Result<(), Box<dyn Error>> {
    clean_environment()?;

    let own_fonts = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Fonts"))
        // Seatbelt compares real paths. If the folder doesn't exist, no rule is needed.
        .and_then(|folder| folder.canonicalize().ok());
    // The browser process chooses the arguments, so a page process can't ask for this.
    let is_decoder = std::env::args_os()
        .nth(1)
        .is_some_and(|kind| kind == rustybrowser_media::decoders::ARGUMENT);
    lock_down(&profile(token, own_fonts.as_deref(), is_decoder)?)
}

fn lock_down(profile: &str) -> Result<(), Box<dyn Error>> {
    let profile = CString::new(profile)?;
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

fn profile(
    token: &str,
    own_fonts: Option<&Path>,
    is_decoder: bool,
) -> Result<String, Box<dyn Error>> {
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
    if is_decoder {
        profile += DECODER_RULES;
    }
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use rustybrowser_media::demux::{Demuxer, Event, Pieces};
    use rustybrowser_media::mp4::Mp4;
    use rustybrowser_media::system::{self, Decoder};

    use super::{DECODER_RULES, lock_down, profile};

    #[test]
    fn a_token_or_folder_cannot_add_rules() {
        for token in ["", "a\"))(allow default", "a b", "a\\"] {
            assert!(profile(token, None, false).is_err(), "{token}");
        }
        let rules = profile("a.b-1", Some(Path::new("/a\"))(allow default")), false).unwrap();
        assert!(rules.ends_with("(subpath \"/a\\\"))(allow default\"))\n"));
    }

    #[test]
    fn only_decoder_processes_get_more_rules() {
        assert!(!profile("a", None, false).unwrap().contains(DECODER_RULES));
        assert!(profile("a", None, true).unwrap().contains(DECODER_RULES));
    }

    /// Returns how many pictures, or packets with sound, come out of a file.
    fn decode(file: &[u8]) -> usize {
        let mut input = Pieces::default();
        input.push(file);
        input.is_complete = true;
        let mut mp4 = Mp4::new();
        let (mut decoder, mut count) = (None, 0);
        loop {
            match mp4.next(&mut input).unwrap() {
                Event::Header(header) => decoder = system::open(&header.tracks[0]),
                Event::Packet(packet) => match decoder.as_mut().expect("there is no decoder") {
                    Decoder::Pictures(decoder) => {
                        count += decoder.decode(&packet.data, packet.time).unwrap().len();
                    }
                    Decoder::Sound(decoder) => {
                        let samples = decoder.decode(&packet.data).unwrap();
                        count += usize::from(!samples.values.is_empty());
                    }
                },
                Event::End => break,
                _ => {}
            }
        }
        if let Some(Decoder::Pictures(decoder)) = &mut decoder {
            count += decoder.finish().len();
        }
        count
    }

    /// Not a test: the next one runs it in a process of its own, which it locks down.
    #[test]
    #[ignore = "started by another test"]
    fn sandboxed_decoding() {
        system::prepare();
        lock_down(&profile("unused", None, true).unwrap()).unwrap();
        // The second time, everything is made anew.
        for _ in 0..2 {
            let video = decode(include_bytes!("../../media/tests/macos-video.mp4"));
            assert_eq!(video, 30);
            assert!(decode(include_bytes!("../../media/tests/macos-sound.mp4")) >= 21);
        }
    }

    #[test]
    fn the_sandbox_lets_decoders_work() {
        let name = module_path!().split_once("::").unwrap().1;
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("{name}::sandboxed_decoding"),
                "--exact",
                "--ignored",
            ])
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&output.stdout);
        assert!(output.contains("1 passed"), "{output}");
    }
}
