//! The vault program. Only the browser starts it: see `launch`.

use std::process::ExitCode;

use rustybrowser_vault::session::{Choice, Limit, Question, Session, Surroundings};
#[cfg(feature = "test-prompts")]
use rustybrowser_vault::session::{TIME_TO_READ, Time};
use rustybrowser_vault::setup::{Notices, Places};
use rustybrowser_vault::sites::Shown;
use rustybrowser_vault::{Result, device, harden, launch, secret::SecretString};

#[cfg(all(feature = "test-prompts", not(debug_assertions)))]
compile_error!("test-prompts answers for the person, so it must never be in a real build");

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            note(&error.to_string());
            eprintln!("The vault can't start: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    // Before there is anything to protect.
    harden::protect_process()?;
    note("protected");
    let connection = launch::connect()?;
    launch::check_parent()?;
    note("connected");

    let places = Places::standard()?;
    let _lock = places.lock()?;
    note("locked the folder");
    let device = device::load_or_create(&places.folder, places.has_vault())?;
    note("has the device secret");
    let folder = places.folder.clone();
    // Fails on every computer without a chip, and then everything stays as it was.
    std::thread::spawn(move || device::upgrade(&folder));
    let window = Window::new(&places);
    Session::new(places, device.key, window).serve(connection);
    Ok(())
}

/// Tells the attack tests how far the vault got, because nothing else can be seen from outside.
#[cfg(feature = "test-prompts")]
fn note(text: &str) {
    use std::io::Write;

    let folder = ["LOCALAPPDATA", "HOME"].map(std::env::var_os);
    let Some(folder) = folder.into_iter().flatten().next() else {
        return;
    };
    let path = std::path::Path::new(&folder).join("test-notes");
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path);
    let _ = file.and_then(|mut file| writeln!(file, "{text}"));
}

#[cfg(not(feature = "test-prompts"))]
fn note(_: &str) {}

/// Stands in for the vault's window, which isn't built yet. Nobody can be asked, so every answer
/// is no, and the vault stays locked.
#[cfg(not(feature = "test-prompts"))]
struct Window;

#[cfg(not(feature = "test-prompts"))]
impl Window {
    fn new(_: &Places) -> Self {
        Self
    }
}

#[cfg(not(feature = "test-prompts"))]
impl Surroundings for Window {
    fn password(&mut self, _: &Question, _: bool, _: &Limit) -> Option<SecretString> {
        None
    }

    fn agrees(&mut self, _: &Question, _: &Limit) -> bool {
        false
    }

    fn choose(&mut self, _: &Shown, _: &[Choice], _: &Limit) -> Option<usize> {
        None
    }

    fn hears_about_backups(&mut self, _: Result<Notices>) {}
}

/// Types what the attack tests wrote to a file, and says yes to everything. Without the file, the
/// question stays open.
#[cfg(feature = "test-prompts")]
struct Window {
    password: std::path::PathBuf,
    /// Added to the clock, so that no test has to wait until a person would have read a question.
    read_for: std::time::Duration,
}

#[cfg(feature = "test-prompts")]
impl Window {
    fn new(places: &Places) -> Self {
        Self {
            password: places.folder.join("test-password"),
            read_for: std::time::Duration::ZERO,
        }
    }
}

#[cfg(feature = "test-prompts")]
impl Surroundings for Window {
    fn password(&mut self, _: &Question, was_wrong: bool, limit: &Limit) -> Option<SecretString> {
        if was_wrong {
            return None;
        }
        while !limit.is_over(self.time()) {
            if let Ok(password) = std::fs::read_to_string(&self.password) {
                return Some(SecretString::new(password));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    }

    fn agrees(&mut self, _: &Question, _: &Limit) -> bool {
        self.read_for += TIME_TO_READ;
        true
    }

    fn choose(&mut self, _: &Shown, _: &[Choice], _: &Limit) -> Option<usize> {
        self.read_for += TIME_TO_READ;
        Some(0)
    }

    fn hears_about_backups(&mut self, found: Result<Notices>) {
        note(&format!("backups: {found:?}"));
    }

    fn time(&self) -> Time {
        Time {
            steady: std::time::Instant::now() + self.read_for,
            of_day: rustybrowser_vault::model::now(),
        }
    }
}
