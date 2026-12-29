//! Starts real programs. There is no separate helper: this test program starts itself, and
//! [`play_other_roles`] then makes it act as the vault, or as a browser that crashes.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustybrowser_vault::Error;
use rustybrowser_vault::launch::{self, Connection, MESSAGE_LIMIT, Vault};

/// Set by the browser side for the vault.
const VAULT: &str = "RUSTYBROWSER_VAULT_CONNECTION";
/// Set by a test here for a browser that will crash, with the folder to use.
const BROWSER: &str = "LAUNCH_TEST_BROWSER";
const NO_CONNECTION: i32 = 3;
/// For what should happen soon, but may take long on a busy machine. Only a failure waits this long.
const PLENTY: Duration = Duration::from_secs(60);

/// Every test calls this first. In a program that a test has started, it never returns.
fn play_other_roles() {
    static ONLY_ONE: Mutex<()> = Mutex::new(());
    if std::env::var_os(VAULT).is_some() {
        let _guard = ONLY_ONE.lock();
        be_the_vault();
        std::process::exit(0);
    }
    if let Some(folder) = std::env::var_os(BROWSER) {
        let _guard = ONLY_ONE.lock();
        be_a_browser(Path::new(&folder));
    }
}

fn be_the_vault() {
    #[cfg(target_os = "linux")]
    let open_at_start = open_files();
    let Ok(connection) = launch::connect() else {
        std::process::exit(NO_CONNECTION);
    };
    assert!(launch::connect().is_err(), "a second connection");

    while let Ok(Some(message)) = connection.receive() {
        let text = std::str::from_utf8(&message).unwrap_or_default();
        let answer = match text.split_once(' ').unwrap_or((text, "")) {
            ("environment", _) => std::env::vars_os()
                .map(|(name, value)| format!("{}={}\n", name.display(), value.display()))
                .collect(),
            ("folder", _) => std::env::current_dir().unwrap().display().to_string(),
            #[cfg(target_os = "linux")]
            ("files", _) => format!("{open_at_start:?}"),
            ("parent", _) => launch::check_parent().is_ok().to_string(),
            ("hang", path) => {
                let file = File::create(path).unwrap();
                file.lock().unwrap();
                connection.send(b"locked").unwrap();
                loop {
                    thread::park();
                }
            }
            ("lock", path) => {
                let file = File::create(path).unwrap();
                file.lock().unwrap();
                // Stays locked until the program ends.
                std::mem::forget(file);
                "locked".into()
            }
            ("cut", _) => {
                // More than the system takes at once, and nobody reads it.
                thread::scope(|scope| {
                    scope.spawn(|| connection.send(&vec![1; MESSAGE_LIMIT]));
                    thread::sleep(Duration::from_millis(300));
                    std::process::exit(0);
                })
            }
            _ => {
                connection.send(&message).unwrap();
                continue;
            }
        };
        connection.send(answer.as_bytes()).unwrap();
    }
}

#[cfg(target_os = "linux")]
fn open_files() -> Vec<i32> {
    (0..4096)
        // SAFETY: reading the flags of a file that may not be open is harmless.
        .filter(|file| unsafe { libc::fcntl(*file, libc::F_GETFD) } >= 0)
        .collect()
}

/// Starts a vault that hangs, and waits to be stopped the hard way.
fn be_a_browser(folder: &Path) -> ! {
    let vault = launch::start(&this_program()).unwrap();
    let lock = folder.join("lock");
    assert_eq!(ask(&vault, &format!("hang {}", lock.display())), "locked");
    File::create(folder.join("ready")).unwrap();
    loop {
        thread::park();
    }
}

fn this_program() -> PathBuf {
    std::env::current_exe().unwrap()
}

fn start() -> Vault {
    launch::start(&this_program()).unwrap()
}

fn text(connection: &Connection) -> String {
    let answer = connection.receive().unwrap().expect("the vault has ended");
    String::from_utf8(answer.to_vec()).unwrap()
}

fn ask(vault: &Vault, request: &str) -> String {
    vault.connection.send(request.as_bytes()).unwrap();
    text(&vault.connection)
}

/// Held while something could be inherited by a program that a test starts without the vault's
/// own way of starting programs.
fn without_other_starts() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// This program in another role.
fn plain_start(name: &str, value: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(this_program());
    command
        .env(name, value)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > PLENTY {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
fn messages_go_both_ways() {
    play_other_roles();
    let mut vault = start();
    assert_ne!(vault.child.id(), std::process::id());
    assert_eq!(ask(&vault, "hello"), "hello");
    assert_eq!(ask(&vault, ""), "");
    assert!(!vault.child.wait(Duration::ZERO).unwrap());

    // Far more than the system holds back, so this only works if both sides move at once.
    let message = vec![7; 10_000];
    thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..500 {
                vault.connection.send(&message).unwrap();
            }
        });
        for _ in 0..500 {
            assert!(**vault.connection.receive().unwrap().unwrap() == message);
        }
    });
}

#[test]
fn messages_have_a_limit() {
    play_other_roles();
    let vault = start();
    let largest = vec![7; MESSAGE_LIMIT];
    vault.connection.send(&largest).unwrap();
    assert!(**vault.connection.receive().unwrap().unwrap() == largest);

    let result = vault.connection.send(&vec![7; MESSAGE_LIMIT + 1]);
    assert!(matches!(result, Err(Error::Refused(_))));
    assert_eq!(ask(&vault, "still works"), "still works");
}

#[test]
fn a_vault_that_ends_in_the_middle_of_a_message_is_noticed() {
    play_other_roles();
    let mut vault = start();
    vault.connection.send(b"cut").unwrap();
    assert!(vault.child.wait(PLENTY).unwrap());
    assert!(matches!(vault.connection.receive(), Err(Error::Damaged(_))));
}

#[test]
fn the_vault_ends_when_the_browser_lets_go() {
    play_other_roles();
    let folder = tempfile::tempdir().unwrap();

    // By itself, once the connection is closed.
    let Vault {
        connection,
        mut child,
    } = start();
    drop(connection);
    assert!(child.wait(PLENTY).unwrap());

    // Even if it's stuck.
    for request in ["lock", "hang"] {
        let path = folder.path().join(request);
        let vault = start();
        assert_eq!(
            ask(&vault, &format!("{request} {}", path.display())),
            "locked"
        );
        let file = File::open(&path).unwrap();
        assert!(file.try_lock().is_err());
        drop(vault);
        assert!(wait_for(|| file.try_lock().is_ok()));
    }
}

#[test]
fn the_vault_ends_when_the_browser_crashes() {
    play_other_roles();
    let folder = tempfile::tempdir().unwrap();
    let mut browser = {
        let _guard = without_other_starts();
        plain_start(BROWSER, folder.path()).spawn().unwrap()
    };
    let ready = folder.path().join("ready");
    let started = wait_for(|| ready.exists());
    let file = File::open(folder.path().join("lock"));
    let running = file.as_ref().is_ok_and(|file| file.try_lock().is_err());
    browser.kill().unwrap();
    browser.wait().unwrap();
    assert!(started && running);
    // The vault hangs, and gets a few seconds on Linux and macOS.
    let file = file.unwrap();
    assert!(wait_for(|| file.try_lock().is_ok()));
}

#[test]
fn starting_without_a_connection_fails() {
    play_other_roles();
    assert!(matches!(launch::connect(), Err(Error::Refused(_))));

    // Someone who knows the variable, but has no connection to go with it.
    for value in ["", "stdin", "4,8", "4,4", "-1,-2", "99999999,99999998"] {
        let _guard = without_other_starts();
        for piped in [false, true] {
            let mut command = plain_start(VAULT, value);
            if piped {
                command.stdin(Stdio::piped());
            }
            let mut child = command.spawn().unwrap();
            let status = child.wait().unwrap();
            assert_eq!(status.code(), Some(NO_CONNECTION), "{value} {piped}");
        }
    }
}

#[test]
fn only_a_full_path_can_be_started() {
    play_other_roles();
    for path in ["vault", "./vault", ""] {
        let result = launch::start(Path::new(path));
        assert!(matches!(result, Err(Error::Refused(_))));
    }
    let folder = tempfile::tempdir().unwrap();
    let result = launch::start(&folder.path().join("missing"));
    assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
}

#[test]
fn nothing_else_is_inherited() {
    play_other_roles();
    let _guard = without_other_starts();
    let (mut reader, writer) = io::pipe().unwrap();
    make_inheritable(&writer);
    let vault = start();
    drop(writer);

    // The end only comes when nobody has the other side of the pipe any more.
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || sender.send(reader.read(&mut [0])));
    let read = receiver.recv_timeout(PLENTY);
    assert_eq!(read.expect("the vault has the pipe").unwrap(), 0);
    assert_eq!(ask(&vault, "hello"), "hello");

    #[cfg(target_os = "linux")]
    assert_eq!(ask(&vault, "files"), "[0, 1, 2]");
}

/// Closing the new process must not close the browser, whose own helpers may have to look into it.
#[cfg(target_os = "linux")]
#[test]
fn starting_a_vault_leaves_the_browser_as_it_was() {
    play_other_roles();
    // SAFETY: takes no arguments and returns a number.
    let is_open = || unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
    let before = is_open();
    let vault = start();
    assert_eq!(ask(&vault, "hello"), "hello");
    assert_eq!(is_open(), before);
}

#[cfg(unix)]
fn make_inheritable(file: &impl std::os::fd::AsRawFd) {
    // SAFETY: the file is open.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) };
    assert_eq!(result, 0);
}

#[cfg(windows)]
fn make_inheritable(file: &impl std::os::windows::io::AsRawHandle) {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    // SAFETY: the handle is open.
    let result = unsafe {
        SetHandleInformation(
            file.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    };
    assert_ne!(result, 0);
}

#[test]
fn the_environment_is_clean() {
    play_other_roles();
    // Set by Cargo, so there is something to leave out.
    assert!(std::env::var_os("PATH").is_some());
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());

    let vault = start();
    let environment = ask(&vault, "environment");
    let names: Vec<String> = environment
        .lines()
        .filter_map(|line| Some(line.split_once('=')?.0.to_uppercase()))
        .collect();
    assert!(names.iter().any(|name| name == VAULT));
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    assert_eq!(
        names.iter().any(|name| name == home),
        std::env::var_os(home).is_some()
    );
    for name in &names {
        assert!(
            !["LD_", "DYLD_", "CARGO", "RUST_"]
                .iter()
                .any(|start| name.starts_with(start))
                && !["PATH", "PATHEXT", "PSMODULEPATH"].contains(&name.as_str()),
            "{name}"
        );
    }

    let folder = ask(&vault, "folder");
    if cfg!(windows) {
        assert!(folder.to_lowercase().ends_with(r"\system32"), "{folder}");
        assert!(names.iter().any(|name| name == "SYSTEMROOT"));
        // Windows keeps the places of most folders as "%SystemDrive%\Users" and the like.
        let drive = environment
            .lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| name.eq_ignore_ascii_case("SYSTEMDRIVE"))
            .map(|(_, value)| value);
        assert!(drive.is_some_and(|drive| folder.starts_with(drive) && drive.len() == 2));
        for name in ["PUBLIC", "ALLUSERSPROFILE", "PROGRAMFILES"] {
            let expected = std::env::var_os(name).is_some();
            assert_eq!(names.iter().any(|own| own == name), expected, "{name}");
        }
    } else {
        assert_eq!(folder, "/");
    }
}

#[test]
fn the_browser_must_be_in_the_same_folder() {
    play_other_roles();
    assert_eq!(ask(&start(), "parent"), "true");

    let folder = tempfile::tempdir().unwrap();
    let copy = folder.path().join("vault.exe");
    fs::copy(this_program(), &copy).unwrap();
    // Linux doesn't start a file while a program that another test starts still has it open.
    let mut vault = None;
    assert!(wait_for(|| {
        vault = launch::start(&copy).ok();
        vault.is_some()
    }));
    let expected = cfg!(feature = "test-prompts").to_string();
    assert_eq!(ask(&vault.unwrap(), "parent"), expected);
}
