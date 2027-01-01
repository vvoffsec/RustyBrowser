//! Makes the system open links with this browser. Only the person can want that, in the settings.
//!
//! macOS has no part in this yet: it tells a program about links in its own way.

use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;

#[cfg(any(windows, target_os = "linux"))]
use crate::versions;

/// Whether links open here. Nothing if this system can't tell, or if it can't be changed. This can
/// take a moment.
#[cfg(target_os = "linux")]
pub fn is_default() -> Option<bool> {
    versions::start_program()?;
    let answer = settings(&["check", BROWSER, FILE]).ok()?;
    Some(answer.trim() == "yes")
}

/// Returns what the person still has to do, or that it's done.
#[cfg(target_os = "linux")]
pub fn become_default() -> io::Result<&'static str> {
    use rustybrowser_vault::data_folder;

    let program = versions::start_program().ok_or(io::ErrorKind::NotFound)?;
    let folder = data_folder::local().ok_or(io::ErrorKind::NotFound)?;
    let folder = folder.join("applications");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join(FILE), entry(&program)?)?;
    settings(&["set", BROWSER, FILE])?;
    match is_default() {
        Some(true) => Ok("Links from other programs open in RustyBrowser now."),
        _ => Err(io::Error::other("the desktop didn't accept it")),
    }
}

#[cfg(target_os = "linux")]
const BROWSER: &str = "default-web-browser";
#[cfg(target_os = "linux")]
pub const FILE: &str = "io.github.vvoffsec.RustyBrowser.desktop";

/// Every desktop keeps this somewhere else. This program knows all of them.
#[cfg(target_os = "linux")]
fn settings(arguments: &[&str]) -> io::Result<String> {
    let output = std::process::Command::new("xdg-settings")
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(reason.trim().to_owned()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// <https://specifications.freedesktop.org/desktop-entry-spec/latest/>
#[cfg(target_os = "linux")]
fn entry(program: &Path) -> io::Result<String> {
    // `env` would take one with `=` for a variable.
    let program = program.to_str().filter(|it| !it.contains(['\n', '=']));
    let program = program.ok_or(io::ErrorKind::InvalidFilename)?;
    let mut quoted = String::new();
    for letter in program.chars() {
        match letter {
            // Once for the quotes, and all of it once more because it's a text in this file.
            '\\' => quoted.push_str(r"\\\\"),
            '"' | '`' | '$' => quoted.extend([r"\\", letter.encode_utf8(&mut [0; 4])]),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(letter),
        }
    }
    // `xdg-settings` looks for the first word as it is, and wouldn't find one with quotes.
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=RustyBrowser\nGenericName=Web Browser\n\
         Exec=env \"{quoted}\" %u\nIcon=web-browser\nTerminal=false\nCategories=Network;WebBrowser;\n\
         MimeType=x-scheme-handler/http;x-scheme-handler/https;\n"
    ))
}

#[cfg(windows)]
pub fn is_default() -> Option<bool> {
    use windows_sys::Win32::UI::Shell::{ASSOCSTR_PROGID, AssocQueryStringW};
    use windows_sys::w;

    versions::start_program()?;
    let mut class = [0; 256];
    let mut length = class.len() as u32;
    // SAFETY: the texts end with a zero, and the call gets the room that there is.
    let result = unsafe {
        let (what, class) = (w!("https"), class.as_mut_ptr());
        AssocQueryStringW(
            0,
            ASSOCSTR_PROGID,
            what,
            std::ptr::null(),
            class,
            &mut length,
        )
    };
    let class = class.split(|letter| *letter == 0).next()?;
    Some(result == 0 && String::from_utf16_lossy(class) == CLASS)
}

/// Windows leaves the choice to the person, in its own settings. It only offers browsers that have
/// said there what they can do.
/// <https://learn.microsoft.com/windows/win32/shell/default-programs>
#[cfg(windows)]
pub fn become_default() -> io::Result<&'static str> {
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

    const ABOUT: &str = r"Software\Clients\StartMenuInternet\RustyBrowser\Capabilities";
    let program = versions::start_program().ok_or(io::ErrorKind::NotFound)?;
    // No path can have quotes in it.
    let program = program.to_str().ok_or(io::ErrorKind::InvalidFilename)?;
    if program.contains('%') {
        // Windows would put the address in there.
        return Err(io::ErrorKind::InvalidFilename.into());
    }
    let class = format!(r"Software\Classes\{CLASS}");
    let addresses = format!(r"{ABOUT}\URLAssociations");
    let icon = format!("{program},0");
    for (key, name, value) in [
        (&*class, "", "RustyBrowser"),
        (&class, "URL Protocol", ""),
        (&format!(r"{class}\DefaultIcon"), "", &icon),
        (
            &format!(r"{class}\shell\open\command"),
            "",
            &format!("\"{program}\" \"%1\""),
        ),
        (ABOUT, "ApplicationName", "RustyBrowser"),
        (ABOUT, "ApplicationDescription", "Opens websites"),
        (ABOUT, "ApplicationIcon", &icon),
        (&addresses, "http", CLASS),
        (&addresses, "https", CLASS),
        (r"Software\RegisteredApplications", "RustyBrowser", ABOUT),
    ] {
        write(key, name, value)?;
    }
    // SAFETY: this event has nothing to point at.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
    let choice = "ms-settings:defaultapps?registeredAppUser=RustyBrowser";
    crate::downloads::open(choice.as_ref());
    Ok("Choose RustyBrowser in the settings of Windows, which open now.")
}

#[cfg(windows)]
const CLASS: &str = "RustyBrowserHTML";

/// Writes a text to the person's own part of the registry.
#[cfg(windows)]
pub fn write(key: &str, name: &str, value: &str) -> io::Result<()> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};

    let [key, name, value] =
        [key, name, value].map(|text| text.encode_utf16().chain([0]).collect::<Vec<_>>());
    let length = size_of_val(&*value) as u32;
    // SAFETY: the texts end with a zero, and the length is that of the value in bytes.
    let error = unsafe {
        let value = value.as_ptr().cast();
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            value,
            length,
        )
    };
    match error {
        0 => Ok(()),
        _ => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

#[cfg(target_os = "macos")]
pub fn is_default() -> Option<bool> {
    None
}

#[cfg(target_os = "macos")]
pub fn become_default() -> io::Result<&'static str> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_program_can_be_in_any_folder() {
        let line = |program: &str| {
            let entry = entry(program.as_ref()).unwrap();
            let line = entry.lines().find_map(|line| line.strip_prefix("Exec="));
            line.unwrap().to_owned()
        };
        assert_eq!(line("/my apps/Browser"), r#"env "/my apps/Browser" %u"#);
        assert_eq!(line(r#"/a"b$c\d%u"#), r#"env "/a\\"b\\$c\\\\d%%u" %u"#);
        for odd in ["/a\nb", "/a=b/c"] {
            assert!(entry(odd.as_ref()).is_err());
        }
    }
}
