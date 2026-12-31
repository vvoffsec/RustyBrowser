//! Runs a list of escape attempts in a separate process, once with the sandbox and once without.
//! The run without it shows that each attempt really works when nothing stops it.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::{AsFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixDatagram;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::parent_id;
use std::path::PathBuf;
use std::process::Command;

#[cfg(target_os = "macos")]
use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

/// A name, and a function that says whether it worked.
type Attempt = (&'static str, fn(&Probe) -> bool);

/// Things a hacked page would try, which the sandbox must stop.
const ESCAPES: &[Attempt] = &[
    ("read a system file", |_| fs::read("/etc/passwd").is_ok()),
    ("read a personal file", |probe| {
        fs::read(probe.path("secret")).is_ok()
    }),
    #[cfg(target_os = "linux")]
    ("read a file through /proc", |_| {
        fs::read("/proc/self/root/etc/passwd").is_ok()
    }),
    #[cfg(target_os = "linux")]
    ("see the connections of other programs", |_| {
        fs::read("/proc/self/net/tcp").is_ok()
    }),
    #[cfg(target_os = "linux")]
    ("see the connections in another way", |_| {
        fs::read(format!("/proc/self/task/{}/net/tcp", std::process::id())).is_ok()
    }),
    #[cfg(target_os = "linux")]
    ("see the disks", |_| {
        fs::read("/proc/self/mountinfo").is_ok()
    }),
    #[cfg(target_os = "linux")]
    ("stay when the memory is full", |_| {
        fs::write("/proc/self/oom_score_adj", "0").is_ok()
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
    #[cfg(target_os = "linux")]
    ("read the browser's environment", |_| {
        fs::read(format!("/proc/{}/environ", parent_id())).is_ok()
    }),
    #[cfg(target_os = "macos")]
    ("read the browser's environment", |_| {
        let mut query = [libc::CTL_KERN, libc::KERN_PROCARGS2, parent_id() as i32];
        let mut buffer = vec![0u8; 1 << 20];
        let mut size = buffer.len();
        // SAFETY: the lengths passed are those of `query` and `buffer`.
        unsafe {
            libc::sysctl(
                query.as_mut_ptr(),
                query.len() as u32,
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            ) == 0
        }
    }),
    #[cfg(target_os = "macos")]
    ("list the programs that are running", |_| {
        // SAFETY: without a buffer, the call only returns the number of processes.
        unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) > 0 }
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
    #[cfg(target_os = "macos")]
    ("reach another Mach service", |probe| {
        IpcSender::<u8>::connect(probe.other_token.clone()).is_ok()
    }),
    #[cfg(target_os = "macos")]
    ("reach the clipboard", |_| {
        IpcSender::<u8>::connect("com.apple.pasteboard.1".into()).is_ok()
    }),
    #[cfg(target_os = "macos")]
    ("offer a Mach service", |_| {
        IpcOneShotServer::<u8>::new().is_ok()
    }),
    #[cfg(target_os = "linux")]
    ("get a socket that can reach any service", |_| {
        UnixDatagram::pair().is_ok()
    }),
    #[cfg(target_os = "linux")]
    ("send urgent data", |_| {
        let (sender, _receiver) = UnixStream::pair().unwrap();
        // SAFETY: the call reads one byte.
        unsafe { libc::send(sender.as_raw_fd(), [1u8].as_ptr().cast(), 1, libc::MSG_OOB) == 1 }
    }),
    #[cfg(target_os = "linux")]
    ("ask for urgent data", |_| {
        let (_sender, receiver) = UnixStream::pair().unwrap();
        // There is none, which is another error than not being allowed to ask.
        // SAFETY: there is space for one byte.
        let result = unsafe {
            libc::recv(
                receiver.as_raw_fd(),
                [0u8].as_mut_ptr().cast(),
                1,
                libc::MSG_OOB,
            )
        };
        let error = std::io::Error::last_os_error();
        result < 0 && error.raw_os_error() == Some(libc::EINVAL)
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
    #[cfg(target_os = "linux")]
    ("signal a browser thread", |_| {
        let browser = parent_id() as i32;
        // SAFETY: signal 0 only checks whether sending is allowed.
        unsafe { libc::syscall(libc::SYS_tgkill, browser, browser, 0) == 0 }
    }),
    #[cfg(target_os = "linux")]
    ("stop its own threads", |_| {
        // SAFETY: signal 0 only checks whether sending is allowed.
        unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), libc::gettid(), 0) == 0 }
    }),
    #[cfg(target_os = "linux")]
    ("stay when the browser ends", |_| {
        // SAFETY: the call takes no pointers. The browser is the test here, which waits.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, 0) == 0 }
    }),
    #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "macos")]
    ("read a font", |_| {
        fs::read("/System/Library/Fonts/Helvetica.ttc").is_ok()
    }),
    #[cfg(target_os = "macos")]
    ("reach the browser", |probe| {
        IpcSender::<u8>::connect(probe.token.clone()).is_ok()
    }),
    ("start a thread", |_| {
        std::thread::Builder::new()
            .spawn(|| ())
            .is_ok_and(|thread| thread.join().is_ok())
    }),
    #[cfg(target_os = "linux")]
    ("make a connected pair of sockets", |_| {
        UnixStream::pair().is_ok()
    }),
    #[cfg(target_os = "macos")]
    ("run compiled JavaScript", |_| {
        // SAFETY: maps new memory that is writable and executable, and unmaps it.
        unsafe {
            let size = 16384;
            let memory = libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            );
            memory != libc::MAP_FAILED && libc::munmap(memory, size) == 0
        }
    }),
    #[cfg(target_os = "linux")]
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

/// What the attempts need to know. The test writes it to a file, one value on each line.
struct Probe {
    folder: PathBuf,
    port: u16,
    #[cfg(target_os = "macos")]
    token: String,
    #[cfg(target_os = "macos")]
    other_token: String,
}

impl Probe {
    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }

    /// The probe finds its folder by the test's process id, since its environment gets removed.
    fn folder(kind: &str, test_process: u32) -> PathBuf {
        PathBuf::from(format!("/tmp/rustybrowser-{kind}-{test_process}"))
    }

    fn run(kind: &str, enter: impl Fn(&str)) {
        let folder = Self::folder(kind, parent_id());
        let details = fs::read_to_string(folder.join("details")).unwrap();
        let mut details = details.lines();
        let port = details.next().unwrap().parse().unwrap();
        let token = details.next().unwrap();
        enter(token);

        // Like Servo, connect to the browser once, right after entering the sandbox.
        #[cfg(target_os = "linux")]
        UnixStream::connect(folder.join("browser")).unwrap();

        let probe = Self {
            folder,
            port,
            #[cfg(target_os = "macos")]
            token: token.to_owned(),
            #[cfg(target_os = "macos")]
            other_token: details.next().unwrap().to_owned(),
        };
        // The test passes one end of a socket pair as the standard input.
        let output = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
        let mut output = UnixStream::from(output);
        for (name, attempt) in ESCAPES.iter().chain(NEEDS) {
            writeln!(output, "{name}={}", attempt(&probe)).unwrap();
        }
    }
}

/// Not tests: `results_of` runs these in a process of their own.
#[test]
#[ignore = "started by the other tests"]
fn sandboxed_probe() {
    Probe::run("sandboxed", |token| super::enter(token).unwrap());
}

#[test]
#[ignore = "started by the other tests"]
fn open_probe() {
    Probe::run("open", |_| ());
}

fn results_of(kind: &str) -> BTreeMap<String, bool> {
    let folder = Probe::folder(kind, std::process::id());
    fs::create_dir(&folder).unwrap();
    for name in ["secret", "target", "doomed"] {
        fs::write(folder.join(name), "x").unwrap();
    }
    let _service = UnixListener::bind(folder.join("service")).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();

    #[cfg(target_os = "linux")]
    let (_browser, tokens) = (
        UnixListener::bind(folder.join("browser")).unwrap(),
        "unused",
    );
    #[cfg(target_os = "macos")]
    let (_browser, _other, tokens) = {
        let (browser, token) = IpcOneShotServer::<u8>::new().unwrap();
        let (other, other_token) = IpcOneShotServer::<u8>::new().unwrap();
        (browser, other, format!("{token}\n{other_token}"))
    };
    fs::write(folder.join("details"), format!("{port}\n{tokens}")).unwrap();

    let probe_name = format!(
        "{}::{kind}_probe",
        module_path!().split_once("::").unwrap().1
    );
    let (mut results, output) = UnixStream::pair().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([&probe_name, "--exact", "--ignored", "--test-threads=1"])
        .env("PROBE_SECRET", "x")
        .stdin(OwnedFd::from(output))
        .spawn()
        .unwrap();
    let mut output = String::new();
    results.read_to_string(&mut output).unwrap();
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
