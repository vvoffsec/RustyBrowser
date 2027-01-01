//! Runs the browser and the vault with a home of their own. The vault has to be built with a feature
//! that answers its questions:
//!
//!     cargo build --manifest-path vault/Cargo.toml --target-dir vault/target --features test-prompts

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fs, io};

/// Longer than anything here takes on a slow computer.
pub const LONG: Duration = Duration::from_secs(300);

pub const PASSWORD: &str = "only for tests";

/// A folder with both programs, and another one for everything that they write.
pub struct Computer {
    pub folder: PathBuf,
    pub vault_folder: PathBuf,
}

impl Computer {
    /// Changes the environment, so there can only be one in this file.
    pub fn new() -> Self {
        // On the drive with the programs, so that they don't have to be copied. The name is short,
        // because Linux doesn't allow sockets with a long path.
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(std::process::id().to_string());
        let (programs, home) = (folder.join("programs"), folder.join("home"));
        let data = if cfg!(target_os = "macos") {
            home.join("Library/Application Support")
        } else {
            home.join("data")
        };
        let vault_folder = data.join("RustyBrowser").join("Vault");
        fs::create_dir_all(&programs).unwrap();
        fs::create_dir_all(&vault_folder).unwrap();

        let browser = Path::new(env!("CARGO_BIN_EXE_rustybrowser"));
        let vault = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("vault/target/debug")
            .join(vault_name());
        assert!(vault.exists(), "build the vault first, see above");
        // Windows also needs the libraries that draw.
        let libraries = fs::read_dir(browser.parent().unwrap()).unwrap();
        let libraries = libraries
            .map(|file| file.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "dll"));
        for program in libraries.chain([browser.into(), vault]) {
            let place = programs.join(program.file_name().unwrap());
            if fs::hard_link(&program, &place).is_err() {
                fs::copy(&program, &place).unwrap();
            }
        }

        for (name, value) in [
            ("HOME", &home),
            ("XDG_CACHE_HOME", &home.join("cache")),
            ("XDG_CONFIG_HOME", &home.join("config")),
            ("XDG_DATA_HOME", &data),
            ("LOCALAPPDATA", &data),
            ("TMPDIR", &home),
            ("TMP", &home),
            ("TEMP", &home),
        ] {
            // SAFETY: this is the only test in this file, and no other thread runs yet.
            unsafe { std::env::set_var(name, value) };
        }
        let computer = Self {
            folder,
            vault_folder,
        };
        fs::write(computer.vault_folder.join("test-new-vault"), "").unwrap();
        computer.person_knows(PASSWORD);
        computer
    }

    /// What the person types when the vault asks for the master password. If it's wrong, they don't
    /// try again.
    pub fn person_knows(&self, password: &str) {
        fs::write(self.vault_folder.join("test-password"), password).unwrap();
    }

    /// From now on, the vault's questions stay open until the person knows the password again.
    #[allow(dead_code, reason = "only the test for passkeys needs it")]
    pub fn person_is_away(&self) {
        fs::remove_file(self.vault_folder.join("test-password")).unwrap();
    }

    /// Everything that has this secret in it, except the programs.
    pub fn files_with(&self, secret: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut folders = vec![self.folder.join("home")];
        while let Some(folder) = folders.pop() {
            // A browser that runs can delete a folder meanwhile.
            let files: io::Result<Vec<_>> = fs::read_dir(folder).and_then(Iterator::collect);
            if matches!(&files, Err(error) if error.kind() == io::ErrorKind::NotFound) {
                continue;
            }
            for file in files.unwrap() {
                let path = file.path();
                if path.is_dir() {
                    folders.push(path);
                } else if has(&fs::read(&path).unwrap_or_default(), secret) {
                    found.push(path);
                }
            }
        }
        found
    }
}

fn vault_name() -> String {
    format!("rustybrowser-vault{}", std::env::consts::EXE_SUFFIX)
}

pub fn has(data: &[u8], secret: &str) -> bool {
    data.windows(secret.len())
        .any(|part| part == secret.as_bytes())
}

pub struct Browser {
    pub process: Child,
    log: Option<JoinHandle<Vec<u8>>>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Browser {
    pub fn open(computer: &Computer, address: &str) -> Self {
        let program = format!("rustybrowser{}", std::env::consts::EXE_SUFFIX);
        let mut process = Command::new(computer.folder.join("programs").join(program))
            .arg(address)
            .env_remove("WAYLAND_DISPLAY")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut errors = process.stderr.take().unwrap();
        let log = thread::spawn(move || {
            let mut log = Vec::new();
            let _ = errors.read_to_end(&mut log);
            log
        });
        let log = Some(log);
        Self { process, log }
    }

    /// Closes the window like a person, and returns the log. A test may not press a button on macOS, so
    /// the browser just ends there.
    pub fn close(mut self) -> Vec<u8> {
        if cfg!(target_os = "macos") {
            self.process.kill().unwrap();
        } else {
            quit(self.process.id());
        }
        self.end()
    }

    /// Ends the browser like a person, with its only window or from the Dock. It may ask first.
    #[allow(dead_code, reason = "only the test for quitting needs it")]
    pub fn ask_to_quit(&self) {
        quit(self.process.id());
    }

    /// Waits until the browser has ended, and returns the log.
    pub fn end(mut self) -> Vec<u8> {
        let start = Instant::now();
        while self.process.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < LONG, "the browser doesn't end");
            thread::sleep(Duration::from_millis(50));
        }
        let log = self.log.take().unwrap().join().unwrap();
        eprint!("{}", String::from_utf8_lossy(&log));
        log
    }
}

#[cfg(target_os = "linux")]
fn atom(display: &impl x11rb::protocol::xproto::ConnectionExt, name: &[u8]) -> u32 {
    let reply = display.intern_atom(false, name).unwrap().reply();
    reply.unwrap().atom
}

/// The window of a program, once it has one.
#[cfg(target_os = "linux")]
pub fn window_of(
    display: &impl x11rb::protocol::xproto::ConnectionExt,
    root: u32,
    process: u32,
) -> Option<u32> {
    let process_id = atom(display, b"_NET_WM_PID");
    let windows = display.query_tree(root).unwrap().reply().unwrap().children;
    windows.into_iter().find(|window| {
        let any = x11rb::protocol::xproto::AtomEnum::ANY;
        let id = display.get_property(false, *window, process_id, any, 0, 1);
        let id = id.unwrap().reply();
        id.is_ok_and(|id| id.value32().and_then(|mut id| id.next()) == Some(process))
    })
}

#[cfg(target_os = "linux")]
fn quit(process: u32) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt, EventMask};

    let (display, screen) = x11rb::connect(None).unwrap();
    let root = display.setup().roots[screen].root;
    let window = window_of(&display, root, process).expect("the browser has no window");
    let message = [atom(&display, b"WM_DELETE_WINDOW"), 0, 0, 0, 0];
    let event = ClientMessageEvent::new(32, window, atom(&display, b"WM_PROTOCOLS"), message);
    let sent = display.send_event(false, window, EventMask::NO_EVENT, event);
    sent.unwrap().check().unwrap();
}

/// Moves the mouse and presses keys.
#[cfg(target_os = "linux")]
pub struct Person {
    display: x11rb::rust_connection::RustConnection,
    root: u32,
}

#[cfg(target_os = "linux")]
impl Person {
    /// The browser gets the keyboard.
    pub fn at(browser: &Browser) -> Self {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt, InputFocus};

        let (display, screen) = x11rb::connect(None).unwrap();
        let root = display.setup().roots[screen].root;
        let window = window_of(&display, root, browser.process.id()).expect("there is no window");
        let focus = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
        focus.unwrap().check().unwrap();
        Self { display, root }
    }

    pub fn does(&self, event: u8, detail: u8, (x, y): (i16, i16)) {
        use x11rb::protocol::xtest::ConnectionExt;

        let input = (self.display).xtest_fake_input(event, detail, 0, self.root, x, y, 0);
        input.unwrap().check().unwrap();
        thread::sleep(Duration::from_millis(20));
    }

    pub fn click(&self, place: (i16, i16)) {
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
        };

        self.does(MOTION_NOTIFY_EVENT, 0, place);
        self.does(BUTTON_PRESS_EVENT, 1, place);
        self.does(BUTTON_RELEASE_EVENT, 1, place);
    }
}

/// Tries again and again, and waits longer each time, because a slow computer needs longer.
#[cfg(target_os = "linux")]
pub fn repeat_until<T>(mut act: impl FnMut(Duration) -> Option<T>) -> T {
    let (start, mut pause) = (Instant::now(), Duration::from_millis(500));
    loop {
        if let Some(done) = act(pause) {
            return done;
        }
        assert!(start.elapsed() < LONG, "nothing came of it");
        pause = pause * 3 / 2;
    }
}

/// Without `/F`, this closes the windows of the program.
#[cfg(windows)]
fn quit(process: u32) {
    let result = Command::new("taskkill")
        .args(["/PID", &process.to_string()])
        .status();
    assert!(result.unwrap().success());
}

/// Does the same as "Quit" in the Dock.
#[cfg(target_os = "macos")]
fn quit(process: u32) {
    let script = format!(
        "ObjC.import('AppKit'); \
         $.NSRunningApplication.runningApplicationWithProcessIdentifier({process}).terminate"
    );
    let result = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", &script])
        .status();
    assert!(result.unwrap().success());
}
