//! Asks the system whether the person wants less motion. The browser uses this file too, so on
//! Linux it only needs the standard library and `libc`.

/// Whether the person has switched off animations for all programs. Yes if nobody can tell.
#[cfg(windows)]
pub fn wants_less_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut has_animations = windows_sys::core::BOOL::default();
    let place = (&raw mut has_animations).cast();
    // SAFETY: this one writes a BOOL, and only during the call.
    let is_known = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, place, 0) } != 0;
    !is_known || has_animations == 0
}

#[cfg(target_os = "macos")]
pub fn wants_less_motion() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(target_os = "linux")]
pub use linux::wants_less_motion;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    /// Nobody has settings as large as this. In bytes.
    const LARGEST: u64 = 4 << 20;

    /// Whether the person has switched off animations in GNOME, KDE or GTK. These only write down what
    /// was changed, so no if there is nothing.
    pub fn wants_less_motion() -> bool {
        let variable = |name| std::env::var_os(name).map(PathBuf::from);
        let folder = (variable("XDG_CONFIG_HOME").filter(|folder| folder.is_absolute()))
            .or_else(|| Some(variable("HOME")?.join(".config")));
        folder.is_some_and(|folder| is_still_in(&folder))
    }

    fn is_still_in(folder: &Path) -> bool {
        let is_off_in = |name, key, is_off: fn(&str) -> bool| {
            let text = read(&folder.join(name));
            value(&String::from_utf8_lossy(&text), key).is_some_and(is_off)
        };
        let is_zero = |value: &str| value.parse() == Ok(0.0);
        let is_false = |value: &str| matches!(value, "0" | "false");
        is_off_in_gnome(&read(&folder.join("dconf/user")))
            || is_off_in("kdeglobals", "AnimationDurationFactor", is_zero)
            || is_off_in("gtk-4.0/settings.ini", "gtk-enable-animations", is_false)
            || is_off_in("gtk-3.0/settings.ini", "gtk-enable-animations", is_false)
    }

    /// Empty if there is nothing to read.
    fn read(path: &Path) -> Vec<u8> {
        let mut bytes = Vec::new();
        // Opening a pipe could take for ever without this, which changes nothing for files. Only what
        // is open can't be exchanged any more, so that is what has to be a file.
        let file = (File::options().read(true).custom_flags(libc::O_NONBLOCK)).open(path);
        if let Ok(file) = file
            && file.metadata().is_ok_and(|about| about.is_file())
        {
            let _ = file.take(LARGEST).read_to_end(&mut bytes);
        }
        bytes
    }

    fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
        let mut lines = text.lines().filter_map(|line| line.split_once('='));
        let (_, value) = lines.rfind(|(name, _)| name.trim() == key)?;
        Some(value.trim())
    }

    /// The letter at the end of a value says what it is: `b` for yes or no, `s` for a text.
    fn is_off_in_gnome(file: &[u8]) -> bool {
        // GNOME 50 has the second one instead of the first.
        in_gnome(file, b"/org/gnome/desktop/interface/enable-animations") == Some(b"\0\0b")
            || in_gnome(file, b"/org/gnome/desktop/a11y/interface/reduced-motion")
                == Some(b"reduce\0\0s")
    }

    /// Looks for the value of a setting in GNOME's file, a table in the format GVDB. An entry has a
    /// hash of its whole name, the last part of the name, and where its value is.
    fn in_gnome<'a>(file: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
        let hash = (name.iter()).fold(5381_u32, |hash, letter| {
            hash.wrapping_mul(33).wrapping_add(u32::from(*letter))
        });
        let number = |bytes: &[u8], at: usize| {
            let bytes = bytes.get(at..)?.first_chunk()?;
            Some(u32::from_le_bytes(*bytes))
        };
        let part = |start: u32, end: u32| file.get(start as usize..end as usize);
        if !file.starts_with(b"GVariant") {
            return None;
        }
        let table = part(number(file, 16)?, number(file, 20)?)?;
        // Two lists of numbers that make it quicker to find something come first.
        let lists = u64::from(number(table, 0)? & 0x07ff_ffff) + u64::from(number(table, 4)?);
        let entries = table.get(usize::try_from(8 + 4 * lists).ok()?..)?;
        let entry = entries.as_chunks::<24>().0.iter().find(|&entry| {
            let end_of_name = number(entry, 8).and_then(|start| {
                let length = u16::from_le_bytes([entry[12], entry[13]]);
                part(start, start.checked_add(length.into())?)
            });
            number(entry, 0) == Some(hash) && end_of_name.is_some_and(|end| name.ends_with(end))
        })?;
        part(number(entry, 16)?, number(entry, 20)?)
    }

    #[cfg(test)]
    mod tests {
        use std::collections::BTreeSet;
        use std::io::Write;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        use std::{fs, thread};

        use super::*;

        /// Written by dconf 0.40, with animations switched off and two other settings.
        const GNOME: &[u8] = b"\
        GVariant\0\0\0\0\0\0\0\0\x18\0\0\08\x01\0\0\0\0\0(\x0a\0\0\0\0\0\0\0\x01\0\0\0\x02\0\0\
        \0\x03\0\0\0\x03\0\0\0\x03\0\0\0\x04\0\0\0\x05\0\0\0\x07\0\0\0\x09\0\0\0\xd4\xb5\x02\0\
        \xff\xff\xff\xff8\x01\0\0\x01\0L\0<\x01\0\0@\x01\0\0-\xaee\x0b\x07\0\0\0@\x01\0\0\x0c\0\
        L\0L\x01\0\0P\x01\0\0\x8c\xb5h\xb6\x01\0\0\0P\x01\0\0\x0e\0v\0`\x01\0\0f\x01\0\0KP\x90\
        \x0b\0\0\0\0f\x01\0\0\x04\0L\0l\x01\0\0p\x01\0\0\xc0\x7f_>\x06\0\0\0p\x01\0\0\x11\0v\0\
        \x88\x01\0\0\x8b\x01\0\0\xb9\x88\xfd\xda\x08\0\0\0\x8b\x01\0\0\x08\0L\0\x94\x01\0\0\x9c\
        \x01\0\09\xc5;O\x05\0\0\0\x9c\x01\0\0\x0a\0L\0\xa8\x01\0\0\xb0\x01\0\0\x8c\x02\xd8\xa0\
        \x05\0\0\0\xb0\x01\0\0\x03\0L\0\xb4\x01\0\0\xb8\x01\0\0\xb0\xb7$0\x03\0\0\0\xb8\x01\0\0\
        \x06\0L\0\xc0\x01\0\0\xc4\x01\0\0;o\xaa\x09\x06\0\0\0\xc4\x01\0\0\x0c\0v\0\xd0\x01\0\0\
        \xd6\x01\0\0/\0\0\0\x03\0\0\0preferences/\x02\0\0\0num-workspaces\0\0\x04\0\0\0\0iorg/\
        \0\0\x08\0\0\0enable-animations\0\0\0\0\0\0\0\0\0bdesktop/\0\x06\0\0\0\x07\0\0\0interfa\
        ce/\0\0\x09\0\0\0\x04\0\0\0wm/\0\x01\0\0\0gnome/\0\0\x05\0\0\0clock-format24h\0\0s";

        /// The same for the switch of GNOME 50, and nothing else.
        const GNOME_50: &[u8] = b"\
        GVariant\0\0\0\0\0\0\0\0\x18\0\0\0\xe4\0\0\0\0\0\0(\x07\0\0\0\0\0\0\0\x01\0\0\0\x02\0\0\
        \0\x03\0\0\0\x03\0\0\0\x05\0\0\0\x05\0\0\0D\x023Q\x04\0\0\0\xe4\0\0\0\x0a\0L\0\xf0\0\0\
        \0\xf4\0\0\0KP\x90\x0b\x02\0\0\0\xf4\0\0\0\x04\0L\0\xf8\0\0\0\xfc\0\0\0\xd4\xb5\x02\0\
        \xff\xff\xff\xff\xfc\0\0\0\x01\0L\0\0\x01\0\0\x04\x01\0\0\xb9\x88\xfd\xda\x06\0\0\0\x04\
        \x01\0\0\x08\0L\0\x0c\x01\0\0\x10\x01\0\0\x04\xec35\x03\0\0\0\x10\x01\0\0\x05\0L\0\x18\
        \x01\0\0\x1c\x01\0\0CD\x0e\xff\0\0\0\0\x1c\x01\0\0\x0e\0v\0\x30\x01\0\09\x01\0\0\xb0\xb7$0\
        \x01\0\0\09\x01\0\0\x06\0L\0@\x01\0\0D\x01\0\0interface/\0\0\x05\0\0\0org/\x06\0\0\0/\0\
        \0\0\x01\0\0\0desktop/\x04\0\0\0a11y/\0\0\0\0\0\0\0reduced-motion\0\0\0\0\0\0reduce\0\0\
        sgnome/\0\x03\0\0\0";

        #[test]
        fn gnome_says_whether_animations_are_off() {
            assert!(is_off_in_gnome(GNOME));
            assert!(is_off_in_gnome(GNOME_50));
            let but = |file: &[u8], old: &[u8], new: &[u8]| {
                let at = file.windows(old.len()).position(|it| it == old).unwrap();
                [&file[..at], new, &file[at + old.len()..]].concat()
            };
            assert!(!is_off_in_gnome(&but(GNOME, b"\0\0b", b"\x01\0b")));
            assert!(!is_off_in_gnome(&but(
                GNOME,
                b"enable-anim",
                b"Enable-anim"
            )));
            assert!(!is_off_in_gnome(&but(
                GNOME_50,
                b"reduce\0\0s",
                b"Reduce\0\0s"
            )));
            // Other desktops have a setting with the same last part, but another hash.
            assert!(!is_off_in_gnome(&but(GNOME, b"\xc0\x7f_>", b"\xc1\x7f_>")));
        }

        #[test]
        fn a_broken_file_says_nothing_and_does_no_harm() {
            for end in 0..GNOME.len() {
                is_off_in_gnome(&GNOME[..end]);
                for wrong in [0, 1, 0x7f, 0xff] {
                    let mut broken = GNOME.to_vec();
                    broken[end..].iter_mut().take(4).for_each(|it| *it = wrong);
                    is_off_in_gnome(&broken);
                }
            }
            assert!(!is_off_in_gnome(b""));
            assert!(!is_off_in_gnome(&[0xff; 100]));
        }

        #[test]
        fn things_move_unless_somebody_has_switched_that_off() {
            let kde = "kdeglobals";
            let gtk = "gtk-3.0/settings.ini";
            let cases: [(&str, &[u8], bool); 10] = [
                ("dconf/user", GNOME, true),
                ("dconf/user", GNOME_50, true),
                (kde, b"[KDE]\nAnimationDurationFactor=0\n", true),
                (kde, b"[KDE]\nAnimationDurationFactor=0.5\n", false),
                (kde, b"[KDE]\nSingleClick=false\n", false),
                (gtk, b"[Settings]\ngtk-enable-animations = false\n", true),
                (
                    "gtk-4.0/settings.ini",
                    b"[Settings]\r\ngtk-enable-animations=0\r\n",
                    true,
                ),
                (gtk, b"[Settings]\ngtk-enable-animations=true\n", false),
                (gtk, b"\xff\xfe=\n=\n", false),
                ("other", b"", false),
            ];
            // The browser runs this test too, and has no `tempfile`.
            let folder = format!("less-motion-{}", std::process::id());
            let folder = std::env::temp_dir().join(folder);
            for (place, (name, contents, is_still)) in cases.into_iter().enumerate() {
                let folder = folder.join(place.to_string());
                let path = folder.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
                assert_eq!(is_still_in(&folder), is_still, "{place}");
            }
            fs::remove_dir_all(&folder).unwrap();
            assert!(!is_still_in(&folder));
        }

        /// Whoever opens a pipe in the ordinary way waits for the other end, and then reads from it.
        #[test]
        fn only_a_file_is_ever_read_whatever_takes_its_place() {
            let folder = format!("less-motion-pipe-{}", std::process::id());
            let folder = std::env::temp_dir().join(folder);
            fs::create_dir_all(&folder).unwrap();
            let [file, pipe, link, path] =
                ["file", "pipe", "link", "path"].map(|it| folder.join(it));
            fs::write(&file, "file").unwrap();
            let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
            // SAFETY: the name ends with a zero, and lives until after the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let put = |target: &Path| {
                symlink(target, &link).unwrap();
                fs::rename(&link, &path).unwrap();
            };
            put(&file);
            let is_over = AtomicBool::new(false);
            let found = thread::scope(|scope| {
                scope.spawn(|| {
                    let mut other_end = File::options();
                    other_end.write(true).custom_flags(libc::O_NONBLOCK);
                    while !is_over.load(Relaxed) {
                        put(&pipe);
                        // Fails unless somebody has the pipe open.
                        let _ = other_end.open(&pipe).and_then(|mut it| it.write(b"pipe"));
                        put(&file);
                    }
                });
                let found: BTreeSet<_> = (0..20_000).map(|_| read(&path)).collect();
                is_over.store(true, Relaxed);
                found
            });
            fs::remove_dir_all(&folder).unwrap();
            assert!(!found.contains(&b"pipe"[..]));
        }
    }
}
