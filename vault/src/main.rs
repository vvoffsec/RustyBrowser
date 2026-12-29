//! The vault program. Only the browser starts it: see `launch`.

use std::process::ExitCode;

use rustybrowser_vault::session::{Choice, Limit, Question, Session, Surroundings};
use rustybrowser_vault::setup::Places;
use rustybrowser_vault::sites::Shown;
use rustybrowser_vault::{Result, device, harden, launch, secret::SecretString};

#[cfg(all(feature = "test-prompts", not(debug_assertions)))]
compile_error!("test-prompts answers for the person, so it must never be in a real build");

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("The vault can't start: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    // Before there is anything to protect.
    harden::protect_process()?;
    let connection = launch::connect()?;
    launch::check_parent()?;

    let places = Places::standard()?;
    let _lock = places.lock()?;
    let device = device::load_or_create(&places.folder, places.has_vault())?;
    let folder = places.folder.clone();
    // Fails on every computer without a chip, and then everything stays as it was.
    std::thread::spawn(move || device::upgrade(&folder));
    let window = Window::new(&places);
    Session::new(places, device.key, window).serve(&connection);
    Ok(())
}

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
}

/// Types what the attack tests wrote to a file, and says yes to everything. Without the file, the
/// question stays open.
#[cfg(feature = "test-prompts")]
struct Window(std::path::PathBuf);

#[cfg(feature = "test-prompts")]
impl Window {
    fn new(places: &Places) -> Self {
        Self(places.folder.join("test-password"))
    }
}

#[cfg(feature = "test-prompts")]
impl Surroundings for Window {
    fn password(&mut self, _: &Question, was_wrong: bool, limit: &Limit) -> Option<SecretString> {
        if was_wrong {
            return None;
        }
        while !limit.is_over(self.time()) {
            if let Ok(password) = std::fs::read_to_string(&self.0) {
                return Some(SecretString::new(password));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    }

    fn agrees(&mut self, _: &Question, _: &Limit) -> bool {
        true
    }

    fn choose(&mut self, _: &Shown, _: &[Choice], _: &Limit) -> Option<usize> {
        Some(0)
    }
}
