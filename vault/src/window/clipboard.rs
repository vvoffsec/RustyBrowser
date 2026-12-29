//! Copying and pasting. What was copied from the vault is taken away again after a while.
//!
//! The clipboard belongs to the system: while a password is there, every program can read it. We
//! only ask it to leave the password out of its history and other computers.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

pub use self::system::paste;
use crate::secret::SecretString;

pub const KEEP_FOR: Duration = Duration::from_secs(30);
/// Only one program at a time can use the clipboard, and some take long.
const TRY_AGAIN: Duration = Duration::from_secs(1);
const TRY_FOR: Duration = Duration::from_secs(300);
/// When the vault ends, there is little time.
const LAST_TRIES: Duration = Duration::from_secs(1);
const LAST_TRY_AGAIN: Duration = Duration::from_millis(50);

#[derive(Default)]
pub struct Clipboard(Option<Copied>);

/// The text itself is on a thread of its own, because it takes as long as another program likes to
/// find out whether it's still there.
struct Copied {
    /// Says that the vault ends. Dropped if something else was copied.
    end: Sender<()>,
    /// Ends once the thread has.
    done: Receiver<()>,
}

impl Clipboard {
    /// False if that isn't possible here, as on Wayland without X11.
    pub fn copy(&mut self, text: SecretString, keep_for: Duration) -> bool {
        let Some(mut text) = system::Text::copy(text) else {
            return false;
        };
        let (end, ending) = channel();
        let (thread, done) = channel::<()>();
        std::thread::spawn(move || {
            let _thread = thread;
            let (mut wait, mut again) = (keep_for, TRY_AGAIN);
            let mut last = Instant::now() + keep_for + TRY_FOR;
            loop {
                match ending.recv_timeout(wait) {
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                    Ok(()) => (again, last) = (LAST_TRY_AGAIN, Instant::now() + LAST_TRIES),
                }
                if text.take_back() || Instant::now() >= last {
                    return;
                }
                wait = again;
            }
        });
        self.0 = Some(Copied { end, done });
        true
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        if let Some(copied) = self.0.take()
            && copied.end.send(()).is_ok()
        {
            let _ = copied.done.recv_timeout(2 * LAST_TRIES);
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod system {
    #[cfg(target_os = "linux")]
    use arboard::SetExtLinux;
    #[cfg(windows)]
    use arboard::SetExtWindows;
    use arboard::{Clipboard, Error};

    use super::SecretString;

    pub struct Text {
        text: SecretString,
        /// On X11, whoever has copied something has to hand it out as long as it's there.
        clipboard: Clipboard,
    }

    impl Text {
        pub fn copy(text: SecretString) -> Option<Self> {
            let mut clipboard = Clipboard::new().ok()?;
            let set = clipboard.set().exclude_from_history();
            #[cfg(windows)]
            let set = set.exclude_from_cloud().exclude_from_monitoring();
            set.text(text.reveal()).ok()?;
            Some(Self { text, clipboard })
        }

        /// Leaves alone what the person has copied since then. False if another program is in the way.
        pub fn take_back(&mut self) -> bool {
            match self.clipboard.get_text().map(SecretString::new) {
                Ok(text) if text == self.text => self.clipboard.clear().is_ok(),
                // Something else, or nothing.
                Ok(_) | Err(Error::ContentNotAvailable) => true,
                Err(_) => false,
            }
        }
    }

    pub fn paste() -> Option<SecretString> {
        let text = Clipboard::new().ok()?.get_text().ok()?;
        (!text.is_empty()).then(|| SecretString::new(text))
    }
}

#[cfg(target_os = "macos")]
mod system {
    use objc2::rc::autoreleasepool;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardContentsOptions, NSPasteboardItem, NSPasteboardTypeString,
    };
    use objc2_foundation::{NSArray, NSString, ns_string};

    use super::SecretString;

    /// The system counts how often the contents have changed. So nobody has to read them again to
    /// find out whether they are still ours, which newer versions would ask the person about.
    pub struct Text(isize);

    impl Text {
        pub fn copy(text: SecretString) -> Option<Self> {
            autoreleasepool(|_| {
                let item = NSPasteboardItem::new();
                // SAFETY: a constant of the system.
                let kind = unsafe { NSPasteboardTypeString };
                // Programs that keep a history look for this mark. Both arrive at the same time.
                let mark = ns_string!("org.nspasteboard.ConcealedType");
                let is_ready = item.setString_forType(&NSString::from_str(text.reveal()), kind)
                    && item.setString_forType(ns_string!(""), mark);
                let pasteboard = NSPasteboard::generalPasteboard();
                // Doesn't go to the person's other devices.
                let only_here = NSPasteboardContentsOptions::CurrentHostOnly;
                let count = pasteboard.prepareForNewContentsWithOptions(only_here);
                let items = NSArray::from_retained_slice(&[ProtocolObject::from_retained(item)]);
                (is_ready && pasteboard.writeObjects(&items)).then_some(Self(count))
            })
        }

        /// Leaves alone what the person has copied since then. Nobody can be in the way here.
        pub fn take_back(&mut self) -> bool {
            autoreleasepool(|_| {
                let pasteboard = NSPasteboard::generalPasteboard();
                if pasteboard.changeCount() == self.0 {
                    pasteboard.clearContents();
                }
            });
            true
        }
    }

    pub fn paste() -> Option<SecretString> {
        autoreleasepool(|_| {
            // SAFETY: a constant of the system.
            let kind = unsafe { NSPasteboardTypeString };
            let text = NSPasteboard::generalPasteboard().stringForType(kind)?;
            (!text.is_empty()).then(|| SecretString::new(text.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On X11, arboard hears a moment later that the clipboard was cleared, and then also throws away
    /// what was copied in between. Nobody copies that fast.
    fn settle() {
        std::thread::sleep(Duration::from_millis(200));
    }

    /// One test for everything, because there is only one clipboard.
    #[test]
    fn takes_back_only_what_is_still_ours() {
        let mut clipboard = Clipboard::default();
        #[cfg(target_os = "linux")]
        if std::env::var_os(STANDS_STILL).is_some() {
            assert!(clipboard.copy("from another program".into(), KEEP_FOR));
            println!("has it");
            std::thread::sleep(Duration::from_secs(600));
        }
        let is_possible = clipboard.copy("one".into(), Duration::from_millis(500));
        if cfg!(target_os = "linux") && !is_possible {
            // Set where a display has to be there.
            assert!(std::env::var_os("NEEDS_DISPLAY").is_none(), "no display");
            println!("SKIPPED, no display");
            return;
        }
        assert!(is_possible);
        assert!(paste().is_some_and(|text| text == "one".into()));
        std::thread::sleep(Duration::from_millis(800));
        assert!(paste().is_none());
        settle();

        // The vault ends before the time is over.
        assert!(clipboard.copy("two".into(), KEEP_FOR));
        drop(clipboard);
        assert!(paste().is_none());
        settle();

        let [mut first, mut second] = [Clipboard::default(), Clipboard::default()];
        assert!(first.copy("three".into(), KEEP_FOR) && second.copy("four".into(), KEEP_FOR));
        drop(first);
        assert!(paste().is_some_and(|text| text == "four".into()));
        #[cfg(target_os = "linux")]
        nobody_waits_long_for_another_program();
    }

    /// Set for the copy of this test that plays the other program.
    #[cfg(target_os = "linux")]
    const STANDS_STILL: &str = "CLIPBOARD_TEST_STANDS_STILL";

    /// It has the clipboard, and never answers.
    #[cfg(target_os = "linux")]
    fn nobody_waits_long_for_another_program() {
        use std::io::{BufRead, BufReader};

        let mut clipboard = Clipboard::default();
        assert!(clipboard.copy("five".into(), KEEP_FOR));
        let mut other = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["takes_back_only_what_is_still_ours", "--nocapture"])
            .env(STANDS_STILL, "1")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(other.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap().contains("has it")));
        // SAFETY: only sends a signal, to a process that is still there.
        unsafe { libc::kill(other.id() as i32, libc::SIGSTOP) };
        let start = Instant::now();
        drop(clipboard);
        let took = start.elapsed();
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(took < Duration::from_secs(4), "{took:?}");
    }
}
