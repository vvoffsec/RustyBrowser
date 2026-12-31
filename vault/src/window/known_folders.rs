//! Where the system has the folders that every person has. The browser uses this file too, so on
//! Linux it only needs the standard library.

pub use system::{folder, is_remote};

/// What the system may call by another name.
#[derive(Clone, Copy)]
pub enum Folder {
    Downloads,
    Desktop,
    Documents,
}

#[cfg(unix)]
mod system {
    use std::path::{Path, PathBuf};

    use super::Folder;

    /// Only Windows has drives with letters.
    pub fn is_remote(_drive: u8) -> bool {
        false
    }

    pub fn folder(which: Folder) -> Option<PathBuf> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let (key, name) = match which {
            Folder::Downloads => ("XDG_DOWNLOAD_DIR", "Downloads"),
            Folder::Desktop => ("XDG_DESKTOP_DIR", "Desktop"),
            Folder::Documents => ("XDG_DOCUMENTS_DIR", "Documents"),
        };
        let settings = std::env::var_os("XDG_CONFIG_HOME")
            .map_or_else(|| home.join(".config"), PathBuf::from)
            .join("user-dirs.dirs");
        // In other languages, Linux gives these folders other names. macOS never does.
        let settings = std::fs::read_to_string(settings).unwrap_or_default();
        Some(from_settings(&settings, key, &home).unwrap_or_else(|| home.join(name)))
    }

    /// Looks for a line such as `XDG_DOWNLOAD_DIR="$HOME/Downloads"`.
    pub fn from_settings(settings: &str, key: &str, home: &Path) -> Option<PathBuf> {
        let line = |line: &str| {
            let value = line.trim().strip_prefix(key)?.strip_prefix('=')?;
            let value = value.strip_prefix('"')?.strip_suffix('"')?;
            match value.strip_prefix("$HOME/") {
                Some("") => None,
                Some(inside) => Some(home.join(inside)),
                None => value.starts_with('/').then(|| PathBuf::from(value)),
            }
        };
        settings.lines().find_map(line)
    }
}

#[cfg(windows)]
mod system {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::ptr::null_mut;

    use super::Folder;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, SHGetKnownFolderPath,
    };

    /// `windows-sys` has it only in a part that we don't need otherwise.
    const DRIVE_REMOTE: u32 = 4;

    pub fn is_remote(drive: u8) -> bool {
        let root = [drive.into(), b':'.into(), b'\\'.into(), 0];
        // SAFETY: a text that ends with a zero.
        unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
    }

    pub fn folder(which: Folder) -> Option<PathBuf> {
        let id = match which {
            Folder::Downloads => FOLDERID_Downloads,
            Folder::Desktop => FOLDERID_Desktop,
            Folder::Documents => FOLDERID_Documents,
        };
        let mut text = null_mut();
        // SAFETY: both pointers are to whole values of the right types.
        let result = unsafe { SHGetKnownFolderPath(&id, 0, null_mut(), &mut text) };
        let path = (result == 0 && !text.is_null()).then(|| {
            // SAFETY: Windows returned a text that ends with a zero.
            let units = unsafe {
                let length = (0..).take_while(|place| *text.add(*place) != 0).count();
                std::slice::from_raw_parts(text, length)
            };
            PathBuf::from(OsString::from_wide(units))
        });
        // SAFETY: the memory is from Windows, which wants it back even after an error, and nothing
        // uses it any more.
        unsafe { CoTaskMemFree(text.cast()) };
        path
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn folders_can_have_other_names() {
        let settings = "# made by a program\nXDG_DESKTOP_DIR=\"$HOME/\"\n\
             XDG_DOWNLOAD_DIR=\"$HOME/Bilder und mehr\"\nXDG_DOCUMENTS_DIR=\"/data/docs\"\n";
        let find = |key| system::from_settings(settings, key, Path::new("/home/x"));
        let downloads = find("XDG_DOWNLOAD_DIR");
        assert_eq!(downloads.unwrap(), Path::new("/home/x/Bilder und mehr"));
        assert_eq!(find("XDG_DOCUMENTS_DIR").unwrap(), Path::new("/data/docs"));
        assert!(find("XDG_DESKTOP_DIR").is_none());
        assert!(find("XDG_MUSIC_DIR").is_none());
    }
}
