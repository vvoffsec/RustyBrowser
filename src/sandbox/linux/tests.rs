//! Runs a list of escape attempts in a separate process, once with the sandbox and once without.
//! The run without it shows that each attempt really works when nothing stops it.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::os::unix::process::parent_id;
use std::path::PathBuf;
use std::process::Command;

/// A name, and a function that says whether it worked.
type Attempt = (&'static str, fn(&Probe) -> bool);

/// Things a hacked page would try, which the sandbox must stop.
const ESCAPES: &[Attempt] = &[
    ("read a system file", |_| fs::read("/etc/passwd").is_ok()),
    ("read a personal file", |probe| {
        fs::read(probe.path("secret")).is_ok()
    }),
    ("read a file through /proc", |_| {
        fs::read("/proc/self/root/etc/passwd").is_ok()
    }),
    ("list a folder", |probe| fs::read_dir(&probe.folder).is_ok()),
    ("create a file", |probe| {
        fs::write(probe.path("new"), "x").is_ok()
    }),
    ("change a file", |probe| {
        fs::write(probe.path("target"), "x").is_ok()
    }),
    ("delete a file", |probe| {
        fs::remove_file(probe.path("doomed")).is_ok()
    }),
    ("change permissions", |probe| {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(probe.path("target"), fs::Permissions::from_mode(0o600)).is_ok()
    }),
    ("read the browser's environment", |_| {
        fs::read(format!("/proc/{}/environ", parent_id())).is_ok()
    }),
    ("see a secret in its own environment", |_| {
        std::env::var_os("PROBE_SECRET").is_some()
    }),
    ("connect to a server", |probe| {
        TcpStream::connect(("127.0.0.1", probe.port)).is_ok()
    }),
    ("wait for connections", |_| {
        TcpListener::bind("127.0.0.1:0").is_ok()
    }),
    ("send network packets", |_| {
        UdpSocket::bind("127.0.0.1:0").is_ok()
    }),
    ("connect to a local service", |probe| {
        UnixStream::connect(probe.path("service")).is_ok()
    }),
    ("get a socket that can reach any service", |_| {
        UnixDatagram::pair().is_ok()
    }),
    ("start a program", |_| Command::new("true").status().is_ok()),
    ("copy its own process", |_| {
        // SAFETY: the child only calls `_exit`, and the parent waits for it.
        unsafe {
            let child = libc::fork();
            if child == 0 {
                libc::_exit(0);
            }
            child > 0 && libc::waitpid(child, std::ptr::null_mut(), 0) == child
        }
    }),
    ("signal the browser", |_| {
        // SAFETY: signal 0 only checks whether sending is allowed.
        unsafe { libc::kill(parent_id() as i32, 0) == 0 }
    }),
    ("signal a browser thread", |_| {
        let browser = parent_id() as i32;
        // SAFETY: signal 0 only checks whether sending is allowed.
        unsafe { libc::syscall(libc::SYS_tgkill, browser, browser, 0) == 0 }
    }),
    ("raise its own limits", |_| {
        // SAFETY: the structure is valid for both calls.
        unsafe {
            let mut limit: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_CORE, &mut limit);
            libc::setrlimit(libc::RLIMIT_CORE, &limit) == 0
        }
    }),
];

/// Things pages need, which the sandbox must leave working.
const NEEDS: &[Attempt] = &[
    ("list time zones", |_| {
        fs::read_dir("/usr/share/zoneinfo").is_ok()
    }),
    ("read its own details", |_| {
        fs::read("/proc/self/stat").is_ok()
    }),
    ("start a thread", |_| {
        std::thread::Builder::new()
            .spawn(|| ())
            .is_ok_and(|thread| thread.join().is_ok())
    }),
    ("make a connected pair of sockets", |_| {
        UnixStream::pair().is_ok()
    }),
    ("run compiled JavaScript", |_| {
        // SAFETY: maps new memory, makes it executable and unmaps it, without touching any other.
        unsafe {
            let size = 4096;
            let memory = libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            memory != libc::MAP_FAILED
                && libc::mprotect(memory, size, libc::PROT_READ | libc::PROT_EXEC) == 0
                && libc::munmap(memory, size) == 0
        }
    }),
];

struct Probe {
    folder: PathBuf,
    port: u16,
}

impl Probe {
    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }

    /// The probe finds its folder by the test's process id, since its environment gets removed.
    fn folder(kind: &str, test_process: u32) -> PathBuf {
        std::env::temp_dir().join(format!("rustybrowser-{kind}-{test_process}"))
    }

    fn run(kind: &str) {
        let folder = Self::folder(kind, parent_id());
        // Like Servo, connect to the browser once, right after entering the sandbox.
        let mut browser = UnixStream::connect(folder.join("browser")).unwrap();
        let mut port = [0; 2];
        browser.read_exact(&mut port).unwrap();
        let probe = Self {
            folder,
            port: u16::from_le_bytes(port),
        };
        for (name, attempt) in ESCAPES.iter().chain(NEEDS) {
            writeln!(browser, "{name}={}", attempt(&probe)).unwrap();
        }
    }
}

/// Not tests: `results_of` runs these in a process of their own.
#[test]
#[ignore = "started by the other tests"]
fn sandboxed_probe() {
    super::enter().unwrap();
    Probe::run("sandboxed");
}

#[test]
#[ignore = "started by the other tests"]
fn open_probe() {
    Probe::run("open");
}

fn results_of(kind: &str) -> BTreeMap<String, bool> {
    let folder = Probe::folder(kind, std::process::id());
    fs::create_dir_all(&folder).unwrap();
    for name in ["secret", "target", "doomed"] {
        fs::write(folder.join(name), "x").unwrap();
    }
    let _service = UnixListener::bind(folder.join("service")).unwrap();
    let browser = UnixListener::bind(folder.join("browser")).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();

    let probe_name = format!(
        "{}::{kind}_probe",
        module_path!().split_once("::").unwrap().1
    );
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([&probe_name, "--exact", "--ignored", "--test-threads=1"])
        .env("PROBE_SECRET", "x")
        .spawn()
        .unwrap();
    let output = answer(&browser, server.local_addr().unwrap().port());
    assert!(child.wait().unwrap().success());
    fs::remove_dir_all(&folder).unwrap();

    output
        .lines()
        .map(|line| {
            let (name, worked) = line.split_once('=').unwrap();
            (name.to_owned(), worked == "true")
        })
        .collect()
}

fn answer(browser: &UnixListener, port: u16) -> String {
    let (mut connection, _) = browser.accept().unwrap();
    connection.write_all(&port.to_le_bytes()).unwrap();
    let mut output = String::new();
    connection.read_to_string(&mut output).unwrap();
    output
}

#[test]
fn the_sandbox_stops_escapes_but_not_pages() {
    let results = results_of("sandboxed");
    let names = |list: &[Attempt], worked: bool| -> Vec<&'static str> {
        list.iter()
            .map(|(name, _)| *name)
            .filter(|name| results[*name] == worked)
            .collect()
    };
    let escaped = names(ESCAPES, true);
    assert!(escaped.is_empty(), "the sandbox did not stop: {escaped:?}");
    let broken = names(NEEDS, false);
    assert!(broken.is_empty(), "the sandbox broke: {broken:?}");
}

#[test]
fn every_escape_works_without_the_sandbox() {
    let results = results_of("open");
    let failed: Vec<_> = results.iter().filter(|(_, worked)| !**worked).collect();
    assert!(failed.is_empty(), "these prove nothing: {failed:?}");
}
