//! Shows with the real browser and the real vault that people stay signed in. The vault has to be
//! built with a feature that answers its questions:
//!
//!     cargo build --manifest-path vault/Cargo.toml --target-dir vault/target --features test-prompts
//!     cargo test --test sign_ins -- --ignored

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Longer than anything here takes on a slow computer.
const LONG: Duration = Duration::from_secs(300);

const PASSWORD: &str = "only for tests";

/// What the website knows the person by.
const COOKIE: &str = "made-up-cookie-7f3a";

/// Asks for something with the cookies that the browser has after this page.
const PAGE: &str = "<!DOCTYPE html><script>fetch('/after')</script>";

/// Leads to the website by itself.
const LEADS: &str =
    "<!DOCTYPE html><script>location = `http://localhost:${location.port}/`</script>";

/// A folder with both programs, and another one for everything that they write.
struct Computer {
    folder: PathBuf,
    vault_folder: PathBuf,
}

impl Computer {
    /// Changes the environment, so there can only be one in this file.
    fn new() -> Self {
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
    fn person_knows(&self, password: &str) {
        fs::write(self.vault_folder.join("test-password"), password).unwrap();
    }

    fn saved(&self) -> Vec<u8> {
        fs::read(self.vault_folder.join("sign-ins")).unwrap_or_default()
    }

    /// Waits until the browser has saved something by itself.
    fn wait_until_saved(&self, before: &[u8]) {
        let start = Instant::now();
        while before == self.saved() {
            assert!(start.elapsed() < LONG, "nothing was saved");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Everything that has the cookie in it, except the programs.
    fn files_with_cookie(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut folders = vec![self.folder.join("home")];
        while let Some(folder) = folders.pop() {
            for file in fs::read_dir(folder).unwrap() {
                let path = file.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if has_cookie(&fs::read(&path).unwrap_or_default()) {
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

fn has_cookie(data: &[u8]) -> bool {
    data.windows(COOKIE.len())
        .any(|part| part == COOKIE.as_bytes())
}

/// The path of a request, and whether it has the cookie.
type Seen = (String, bool);

/// `/sign_in`, `/sign_out` and `/lead` do what they say. Everything else only shows a page.
fn serve() -> (u16, Receiver<Seen>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, seen) = channel();
    thread::spawn(move || {
        for connection in server.incoming() {
            let sender = sender.clone();
            thread::spawn(move || answer(connection.unwrap(), &sender));
        }
    });
    (port, seen)
}

fn answer(mut connection: std::net::TcpStream, seen: &Sender<Seen>) {
    let reader = BufReader::new(connection.try_clone().unwrap());
    let head: Vec<_> = reader
        .lines()
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    // Browsers may open a connection and not use it.
    let Some(path) = head.first().and_then(|line| line.split(' ').nth(1)) else {
        return;
    };
    // The browser also asks for a picture for each page, at some moment.
    if path != "/favicon.ico" {
        let _ = seen.send((path.into(), has_cookie(head.join("\n").as_bytes())));
    }
    let cookie = match path {
        "/sign_in" => format!("Set-Cookie: id={COOKIE}; HttpOnly; Max-Age=100000\r\n"),
        "/sign_out" => "Set-Cookie: id=; HttpOnly; Max-Age=0\r\n".into(),
        _ => String::new(),
    };
    let page = if path == "/lead" { LEADS } else { PAGE };
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{cookie}Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

struct Browser {
    process: Child,
    log: Option<JoinHandle<Vec<u8>>>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Browser {
    fn open(computer: &Computer, address: &str) -> Self {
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

    /// Closes the window like a person, right after the last page. What has changed since `before`
    /// has to be saved nevertheless.
    fn close(mut self, computer: &Computer, before: Option<&[u8]>) {
        if cfg!(target_os = "macos") {
            // A test may not press a button there.
            if let Some(before) = before {
                computer.wait_until_saved(before);
            }
            self.process.kill().unwrap();
        } else {
            close_window(self.process.id());
        }
        let start = Instant::now();
        while self.process.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < LONG, "the browser doesn't end");
            thread::sleep(Duration::from_millis(50));
        }
        let log = self.log.take().unwrap().join().unwrap();
        eprint!("{}", String::from_utf8_lossy(&log));
        assert!(!has_cookie(&log), "the cookie is in the log");
    }
}

#[cfg(target_os = "linux")]
fn close_window(process: u32) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask};

    let (display, screen) = x11rb::connect(None).unwrap();
    let root = display.setup().roots[screen].root;
    let atom = |name: &[u8]| {
        let reply = display.intern_atom(false, name).unwrap().reply();
        reply.unwrap().atom
    };
    let process_id = atom(b"_NET_WM_PID");
    let windows = display.query_tree(root).unwrap().reply().unwrap().children;
    let window = windows.into_iter().find(|window| {
        let id = display.get_property(false, *window, process_id, AtomEnum::ANY, 0, 1);
        let id = id.unwrap().reply();
        id.is_ok_and(|id| id.value32().and_then(|mut id| id.next()) == Some(process))
    });
    let window = window.expect("the browser has no window");
    let message = [atom(b"WM_DELETE_WINDOW"), 0, 0, 0, 0];
    let event = ClientMessageEvent::new(32, window, atom(b"WM_PROTOCOLS"), message);
    let sent = display.send_event(false, window, EventMask::NO_EVENT, event);
    sent.unwrap().check().unwrap();
}

/// Without `/F`, this closes the windows of the program.
#[cfg(windows)]
fn close_window(process: u32) {
    let result = Command::new("taskkill")
        .args(["/PID", &process.to_string()])
        .status();
    assert!(result.unwrap().success());
}

#[cfg(target_os = "macos")]
fn close_window(_: u32) {
    unreachable!()
}

#[test]
#[ignore = "opens a browser window"]
fn people_stay_signed_in() {
    let computer = Computer::new();
    let (port, seen) = serve();
    let open = |path: &str| Browser::open(&computer, &format!("http://localhost:{port}{path}"));
    // Whether the page itself had the cookie, and what came after it.
    let next_two = || {
        let first = seen.recv_timeout(LONG).expect("no page was opened");
        let second = seen.recv_timeout(LONG).expect("the page didn't work");
        assert_eq!(second.0, "/after");
        [first.1, second.1]
    };

    // The first sign-in ever. The vault asks for the password because of it, but not at once.
    let before = computer.saved();
    let browser = open("/sign_in");
    assert_eq!(next_two(), [false, true]);
    computer.wait_until_saved(&before);
    assert_eq!(computer.files_with_cookie(), <[PathBuf; 0]>::default());
    browser.close(&computer, None);
    let signed_in = computer.saved();

    // They say no, and later they don't.
    computer.person_knows("something else");
    let browser = open("/");
    assert_eq!(next_two(), [false, false]);
    browser.close(&computer, None);
    assert!(signed_in == computer.saved(), "a no changed something");
    computer.person_knows(PASSWORD);
    // They would say yes now, but nobody asks because of a page that another one leads to.
    let browser = Browser::open(&computer, &format!("http://127.0.0.1:{port}/lead"));
    assert_eq!(seen.recv_timeout(LONG).unwrap(), ("/lead".into(), false));
    assert_eq!(next_two(), [false, false]);
    browser.close(&computer, None);
    let browser = open("/");
    assert_eq!(next_two(), [true, true]);
    browser.close(&computer, None);

    let before = computer.saved();
    let browser = open("/sign_out");
    assert_eq!(next_two(), [true, false]);
    browser.close(&computer, Some(&before));
    let browser = open("/");
    assert_eq!(next_two(), [false, false]);
    browser.close(&computer, None);

    assert_eq!(computer.files_with_cookie(), <[PathBuf; 0]>::default());
    // On Windows, a program that has just ended can't always be removed yet.
    let _ = fs::remove_dir_all(&computer.folder);
}
