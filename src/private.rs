//! Private windows. Each one is a browser of its own, so nothing that another window has can get there,
//! such as cookies, sign-ins or the history. It writes nothing down and forgets all when it closes.

#[cfg(unix)]
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::thread;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::app::log;
use crate::lifetime;
use crate::settings::Settings;

/// The first argument of a private window.
pub const FLAG: &str = "--private";
/// The next one, if the window that opens it says more. Other people on this computer can see the
/// arguments of a program, so nothing private is among them.
const HANDED_OVER: &str = "-";
/// In bytes. There are no more than some settings and an address.
const LONGEST: u64 = 16 << 20;

/// What a private window knows at first.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Start {
    /// Without them, it's as the browser was at first.
    pub settings: Settings,
    /// The page that it opens with, or something to search for.
    pub address: Option<String>,
}

impl Start {
    /// `argument` is the one after the flag.
    pub fn read(argument: Option<String>, input: impl Read) -> Self {
        if argument.as_deref() != Some(HANDED_OVER) {
            return Self {
                address: argument,
                ..Self::default()
            };
        }
        serde_json::from_reader(input.take(LONGEST)).unwrap_or_else(|error| {
            log(&format!(
                "The private window starts without settings: {error}"
            ));
            Self::default()
        })
    }
}

/// Throws away what this program prints from now on, and what its pages do. Many desktops keep that, and
/// it can hold addresses. On Windows, nobody keeps it.
#[cfg(unix)]
pub fn print_nothing() -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let nowhere = File::options().write(true).open("/dev/null")?;
    // SAFETY: both are open, and the standard library allows others to replace this one.
    if unsafe { libc::dup2(nowhere.as_raw_fd(), libc::STDERR_FILENO) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Opens a private window that stays when this one closes.
pub fn open(settings: Settings, address: Option<Url>) -> io::Result<()> {
    let start = Start {
        settings,
        address: address.map(String::from),
    };
    let start = serde_json::to_vec(&start)?;
    let mut command = Command::new(std::env::current_exe()?);
    command.args([FLAG, HANDED_OVER]).stdin(Stdio::piped());
    // As in `print_nothing`, but from the start.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut window = lifetime::start_outliving_browser(&mut command)?;
    // It may take its time to read. Unix also keeps ended programs until somebody asks how they ended.
    thread::spawn(move || {
        if let Some(mut input) = window.stdin.take() {
            let _ = input.write_all(&start);
        }
        window.wait()
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_starts_with_what_it_is_given() {
        let start = Start {
            settings: Settings {
                zoom: 150,
                ..Settings::default()
            },
            address: Some("https://example.com/".into()),
        };
        let input = serde_json::to_vec(&start).unwrap();
        assert_eq!(Start::read(Some("-".into()), &*input), start);
        // It mustn't wait for an input that nobody promised.
        let typed = Start::read(Some("example.com".into()), &*input);
        assert_eq!(typed.address.as_deref(), Some("example.com"));
        assert_eq!(typed.settings, Settings::default());
        assert_eq!(Start::read(None, &*input), Start::default());
        assert_eq!(Start::read(Some("-".into()), &b"{"[..]), Start::default());
    }
}
