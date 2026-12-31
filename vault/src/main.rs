//! The vault program. Only the browser starts it: see `launch`.

use std::process::ExitCode;

#[cfg(feature = "test-prompts")]
use rustybrowser_vault::session::{
    Agreed, Choice, Limit, Question, Surroundings, TIME_TO_READ, Time,
};
use rustybrowser_vault::setup::Places;
use rustybrowser_vault::{Result, device, harden, launch, session::Session};
#[cfg(feature = "test-prompts")]
use rustybrowser_vault::{
    crypto::PasswordCost,
    recovery::RecoveryCode,
    secret::SecretString,
    setup::{self, Notices},
    sites::Shown,
};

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
    #[cfg(feature = "test-prompts")]
    make_vault(&places)?;
    // Without it, the recovery code can still bring everything back.
    // A new one comes only with a new vault, as the files may turn up later.
    let device = device::load(&places.folder).ok();
    note("has the device secret");
    let folder = places.folder.clone();
    // Fails on every computer without a chip, and then everything stays as it was.
    std::thread::spawn(move || device::upgrade(&folder));
    #[cfg(feature = "test-prompts")]
    {
        let window = Window::new(&places);
        Session::new(places, device, window).serve(connection);
    }
    #[cfg(not(feature = "test-prompts"))]
    {
        // The window needs the first thread. Nothing of it is made before somebody needs it.
        let (person, window) = rustybrowser_vault::window::new();
        let mut session = Session::new(places, device, person);
        let orders = session.orders();
        #[cfg(windows)]
        {
            let orders = orders.clone();
            rustybrowser_vault::away::before_sleep(move || {
                let locked = orders.send(rustybrowser_vault::desk::Command::Lock);
                // Not much longer, as the computer waits. The reply comes once the key is wiped.
                let _ = locked.recv_timeout(std::time::Duration::from_secs(1));
            });
        }
        std::thread::spawn(move || session.serve(connection));
        window.run(Box::new(move |command| orders.send(command)));
    }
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

/// Makes a new vault with the password from `test-password`, if there is none and the file
/// `test-new-vault` is beside it. The tests of the browser want this, as the browser's part of the
/// library can't make one.
#[cfg(feature = "test-prompts")]
fn make_vault(places: &Places) -> Result<()> {
    if places.has_vault() || !places.folder.join("test-new-vault").exists() {
        return Ok(());
    }
    let password = std::fs::read_to_string(places.folder.join("test-password"))?;
    let password = SecretString::new(password);
    let (cost, code) = (PasswordCost::FOR_TESTS, RecoveryCode::generate());
    let device = device::create(&places.folder)?;
    setup::create(places, &password, &device, cost, &code)?;
    Ok(())
}

/// Types what the attack tests wrote to a file, and says yes to everything, or "never" while the file
/// `test-never` is there. Without the first file, the question stays open.
#[cfg(feature = "test-prompts")]
struct Window {
    password: std::path::PathBuf,
    never: std::path::PathBuf,
    /// Added to the clock, so that no test has to wait until a person would have read a question.
    read_for: std::time::Duration,
}

#[cfg(feature = "test-prompts")]
impl Window {
    fn new(places: &Places) -> Self {
        Self {
            password: places.folder.join("test-password"),
            never: places.folder.join("test-never"),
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

    fn agrees(&mut self, _: &Question, _: &Limit) -> Agreed {
        self.read_for += TIME_TO_READ;
        if self.never.exists() {
            Agreed::Never
        } else {
            Agreed::Yes
        }
    }

    fn choose(&mut self, _: &Shown, _: &[Choice], _: &Limit) -> Option<usize> {
        self.read_for += TIME_TO_READ;
        Some(0)
    }

    fn hears_about_backups(&mut self, found: Result<Notices>) {
        note(&format!("backups: {found:?}"));
    }

    fn raiser(&self) -> Box<dyn Fn() + Send> {
        Box::new(|| note("raised"))
    }

    fn time(&self) -> Time {
        Time {
            steady: std::time::Instant::now() + self.read_for,
            ..Time::now()
        }
    }
}
