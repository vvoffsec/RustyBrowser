//! Windows Hello and Touch ID. They bring back a key that the system or its security chip has
//! locked away, so that a faked "yes" is worth nothing: without a real check, nothing in this
//! process knows how to open the key.
//!
//! The chips lock the key with RSA or elliptic curves, which quantum computers may break one day.
//! That doesn't matter here: the locked key never leaves the memory of this process, so nobody can
//! collect it now and open it later. The two files of the vault don't depend on it.

#[cfg_attr(windows, path = "presence/windows.rs")]
#[cfg_attr(target_os = "macos", path = "presence/macos.rs")]
#[cfg_attr(
    not(any(windows, target_os = "macos")),
    path = "presence/password_only.rs"
)]
mod system;

/// What each system has:
/// - `find` returns nothing if this computer or the person has none of these, or doesn't want them.
///   Never shows a prompt. The answer can change at any time, such as when a laptop with Touch ID is
///   closed, so ask again at each unlock. Windows Hello is found only after `set_up`.
/// - `can_set_up`: whether the window should offer `set_up`. Windows Hello works on this computer,
///   but the vault has no key there yet. Never shows a prompt, but can take a moment.
/// - `set_up` makes the vault's key in Windows Hello, which shows a prompt with a reason. Call it
///   when the person asks for Windows Hello while the vault is open. It's needed once for each
///   account, and again if the key is gone, as when the person has removed their PIN. Then seal.
/// - `seal` locks a key away, and doesn't ask the person anything. `Sealed` is only in memory, and
///   worthless once the vault has ended.
/// - `open` shows the system's own prompt with a reason, and waits for the person.
///   [`Error::Refused`](crate::Error::Refused) if they closed it, and any other error if it doesn't
///   work now, such as after too many wrong tries. Then the master password still does.
///
/// `window` is the native handle of the window that a prompt belongs to, or 0. Its thread must go on
/// handling events in the meantime, so call these on another one.
pub use system::{Sealed, can_set_up, find, open, seal, set_up};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    WindowsHello,
    TouchId,
}

#[cfg(test)]
impl Sealed {
    /// For a stand-in that remembers the key itself.
    pub fn for_tests() -> Self {
        Self::default()
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::Error;
    use crate::secret::Key;

    /// Needs a person at a computer with Windows Hello or Touch ID:
    ///
    ///     cargo test --lib presence::tests::by_hand -- --ignored --nocapture
    ///
    /// It says before each prompt what to do, and afterwards what came back and how long it took.
    /// It goes on after a mistake, so that one try shows everything, and fails at the end. If
    /// something opened in less than a second, there was most likely no prompt.
    #[test]
    #[ignore = "needs a person with Windows Hello or Touch ID"]
    fn by_hand() {
        // The prompts have to work with everything that the real program forbids itself.
        crate::harden::protect_process().unwrap();
        if can_set_up() {
            println!("Prompt 0: confirm, to make the vault's key in Windows Hello.");
            set_up("Prompt 0: make a key", 0).unwrap();
        }
        assert!(!can_set_up());
        assert!(find().is_some(), "Windows Hello or Touch ID is ready");

        println!("No prompt may show up now.");
        let key = Key::random();
        let sealed = seal(&key).unwrap();
        std::thread::sleep(Duration::from_secs(3));

        let mut changed = seal(&key).unwrap();
        changed.change();
        let right = Ok(true);
        let steps = [
            ("Prompt 1: confirm", &sealed, right),
            ("Prompt 2: cancel", &sealed, Err(true)),
            ("Prompt 3: confirm", &sealed, right),
            ("Prompt 4: confirm", &changed, Err(false)),
        ];
        let mut mistakes = Vec::new();
        for (text, sealed, wanted) in steps {
            println!("{text}.");
            let start = Instant::now();
            let result = open(sealed, text, 0);
            let took = start.elapsed();
            // Says nothing about the key itself.
            let came = match &result {
                Ok(opened) => format!("opened, and the key is right: {}", *opened == key),
                Err(Error::Io(error)) => {
                    let code = error.raw_os_error().unwrap_or_default();
                    format!("the system's error {code:#010x}")
                }
                Err(error) => error.to_string(),
            };
            println!("  After {} ms: {came}", took.as_millis());
            let got = match &result {
                Ok(opened) => Ok(*opened == key),
                Err(error) => Err(matches!(error, Error::Refused(_))),
            };
            if got != wanted || took < Duration::from_secs(1) {
                mistakes.push(text);
            }
        }
        assert!(mistakes.is_empty(), "not as it should be: {mistakes:?}");
        println!("All as it should be, if you saw every prompt.");
    }
}
