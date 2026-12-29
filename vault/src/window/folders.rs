//! Finds the files that the person may want to import, and names for new ones. There are no file
//! dialogs of the system: they load code of other programs, such as cloud services, into the vault.

use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::date;
use crate::model::now;

/// Nobody reads a longer list, and there is always the field for a path.
const MOST: usize = 20;

pub struct Folders {
    downloads: Option<PathBuf>,
    others: Vec<PathBuf>,
}

pub struct FoundFile {
    pub path: PathBuf,
    /// Seconds since 1970.
    pub changed: u64,
}

/// What the system may call by another name.
#[derive(Clone, Copy)]
enum Folder {
    Downloads,
    Desktop,
    Documents,
}

impl Folders {
    pub fn standard() -> Self {
        Self {
            downloads: system::folder(Folder::Downloads),
            others: [Folder::Desktop, Folder::Documents]
                .into_iter()
                .filter_map(system::folder)
                .collect(),
        }
    }

    #[cfg(test)]
    pub fn in_test(folder: &Path) -> Self {
        Self {
            downloads: Some(folder.join("Downloads")),
            others: vec![folder.join("Desktop")],
        }
    }

    /// Files whose names end with `ending`, the newest first. Not in folders inside these.
    pub fn find(&self, ending: &str) -> Vec<FoundFile> {
        let mut found: Vec<_> = (self.downloads.iter().chain(&self.others))
            .filter_map(|folder| fs::read_dir(folder).ok())
            .flatten()
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let extension = path.extension()?;
                if !extension.eq_ignore_ascii_case(ending) {
                    return None;
                }
                let about = fs::symlink_metadata(&path).ok()?;
                let changed = about.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
                about.is_file().then_some(FoundFile {
                    path,
                    changed: changed.as_secs(),
                })
            })
            .collect();
        found.sort_by_key(|file| Reverse(file.changed));
        found.truncate(MOST);
        found
    }

    /// A path in Downloads where nothing is yet.
    pub fn new_file(&self, name: &str, ending: &str) -> Option<PathBuf> {
        let folder = self.downloads.as_ref()?;
        let day = date::day(now());
        (1..1000)
            .map(|number| match number {
                1 => folder.join(format!("{name} {day}.{ending}")),
                _ => folder.join(format!("{name} {day} ({number}).{ending}")),
            })
            .find(|path| fs::symlink_metadata(path).is_err())
    }
}

pub const ELSEWHERE: &str = "That file is on another computer, and opening it there could give away \
                             your account. Please copy it to this one first.";

/// Whether opening this may sign in on another computer: Windows does that by itself, and whoever
/// runs that computer can try to work out the password.
pub fn is_elsewhere(path: &Path) -> bool {
    leads_elsewhere(path, system::is_remote)
}

/// `is_remote` says whether a drive, such as `Z`, is a folder of another computer.
fn leads_elsewhere(path: &Path, is_remote: impl Fn(u8) -> bool) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    let bare = text.strip_prefix(r"\\?\");
    match bare.unwrap_or(&text).as_bytes() {
        [drive, b':', ..] => is_remote(*drive),
        _ => bare.is_some() || text.starts_with(r"\\") || text.starts_with(r"\??\"),
    }
}

/// What the person typed or pasted. Programs that copy a path often put quotes around it.
pub fn typed_path(text: &str) -> Result<PathBuf, &'static str> {
    let text = text.trim();
    let bare = (text.strip_prefix('"')).and_then(|text| text.strip_suffix('"'));
    let path = PathBuf::from(bare.unwrap_or(text));
    if is_elsewhere(&path) {
        Err(ELSEWHERE)
    } else {
        Ok(path)
    }
}

pub fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    crate::sites::Name::new(&name.to_string_lossy())
        .text()
        .into()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_files_and_new_names() {
        let folder = tempfile::tempdir().unwrap();
        let folders = Folders::in_test(folder.path());
        assert!(folders.find("csv").is_empty());
        let (downloads, desktop) = (
            folder.path().join("Downloads"),
            folder.path().join("Desktop"),
        );
        fs::create_dir_all(downloads.join("folder.csv")).unwrap();
        fs::create_dir_all(&desktop).unwrap();
        for path in [
            downloads.join("a.csv"),
            desktop.join("B.CSV"),
            desktop.join("notes.txt"),
            desktop.join("csv"),
        ] {
            fs::write(path, "x").unwrap();
        }
        let names: Vec<_> = (folders.find("csv").iter())
            .map(|file| file_name(&file.path))
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"a.csv".into()) && names.contains(&"B.CSV".into()));

        let first = folders.new_file("Passwords", "csv").unwrap();
        fs::write(&first, "x").unwrap();
        let second = folders.new_file("Passwords", "csv").unwrap();
        assert_ne!(first, second);
        assert!(file_name(&second).ends_with(" (2).csv"));
    }

    #[test]
    fn typed_paths_may_have_quotes() {
        let typed = |text| typed_path(text).unwrap();
        assert_eq!(typed(" \"/a b/c.csv\" "), Path::new("/a b/c.csv"));
        assert_eq!(typed("/a\"b"), Path::new("/a\"b"));
        assert_eq!(typed("\""), Path::new("\""));
    }

    #[test]
    fn files_on_other_computers_are_left_alone() {
        for path in [
            r"\\server\share\a.csv",
            "//server/share/a.csv",
            r"\/server\share\a.csv",
            r"\\?\UNC\server\share\a.csv",
            r"\\.\UNC\server\share\a.csv",
            r"\??\UNC\server\share\a.csv",
            r"//?/unc/server/share/a.csv",
            r"\\server@SSL\share\a.csv",
            " \"\\\\server\\share\\a.csv\" ",
        ] {
            assert_eq!(typed_path(path), Err(ELSEWHERE), "{path}");
        }
        for path in [
            r"C:\a.csv",
            r"\\?\C:\a.csv",
            "/home/a.csv",
            r"\a.csv",
            "a.csv",
            "",
        ] {
            assert!(typed_path(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn drives_of_other_computers_are_left_alone() {
        let elsewhere = |text: &str| leads_elsewhere(Path::new(text), |drive| drive == b'Z');
        for path in [r"Z:\a.csv", "Z:/a.csv", "Z:a.csv", r"\\?\Z:\a.csv"] {
            assert!(elsewhere(path), "{path}");
        }
        for path in [r"C:\a.csv", r"\\?\C:\a.csv", "Z", "/home/Z:/a.csv", ""] {
            assert!(!elsewhere(path), "{path}");
        }
    }

    #[cfg(unix)]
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
