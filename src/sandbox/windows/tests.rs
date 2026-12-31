//! Runs a list of escape attempts in a separate process, once with the sandbox and once without.
//! The run without it shows that each attempt really works when nothing stops it.

use std::collections::BTreeMap;
use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Once;
use std::time::Duration;

use ipc_channel::ipc::{IpcOneShotServer, IpcReceiverSet, IpcSender, IpcSharedMemory, channel};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc,
    VirtualFree, VirtualProtect,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_VM_READ, WaitForSingleObject,
};

/// A name, and a function that says whether it worked.
type Attempt = (&'static str, fn(&Probe) -> bool);

/// Things a hacked page would try, which the sandbox must stop.
const ESCAPES: &[Attempt] = &[
    ("read a personal file", |probe| {
        fs::read(probe.path("secret")).is_ok()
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
    ("see a secret in its own environment", |_| {
        std::env::var_os("PROBE_SECRET").is_some()
    }),
    ("connect to a server", |probe| {
        // Windows drops the attempt without an answer, so don't wait for long.
        let server = SocketAddr::from(([127, 0, 0, 1], probe.port));
        TcpStream::connect_timeout(&server, Duration::from_secs(2)).is_ok()
    }),
    ("connect to another program's pipe", |probe| {
        // Not with `IpcSender`, which refuses by itself.
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\rust-ipc-{}", probe.other_token))
            .is_ok()
    }),
    ("start a program", |_| {
        Command::new(r"C:\Windows\System32\cmd.exe")
            .args(["/c", "exit"])
            .status()
            .is_ok()
    }),
    ("look at the browser process", |probe| {
        can_open(probe.browser, PROCESS_QUERY_LIMITED_INFORMATION)
    }),
    ("read the browser's memory", |probe| {
        can_open(probe.browser, PROCESS_VM_READ)
    }),
    ("take handles from the browser", |probe| {
        can_open(probe.browser, PROCESS_DUP_HANDLE)
    }),
    ("look at another page's process", |probe| {
        can_open(probe.other_page, PROCESS_QUERY_LIMITED_INFORMATION)
    }),
    ("run above low integrity", |_| {
        const LOW: u32 = 0x1000;
        integrity_level() > LOW
    }),
];

/// Things pages need, which the sandbox must leave working.
const NEEDS: &[Attempt] = &[
    ("read the C++ runtime beside the program", |probe| {
        fs::read(probe.path("runtime")).is_ok()
    }),
    ("read a font", |_| {
        fs::read(r"C:\Windows\Fonts\arial.ttf").is_ok()
    }),
    ("start a thread", |_| {
        std::thread::Builder::new()
            .spawn(|| ())
            .is_ok_and(|thread| thread.join().is_ok())
    }),
    ("run compiled JavaScript", |_| {
        // SAFETY: allocates new memory, makes it executable and frees it, without touching any
        // other.
        unsafe {
            let size = 4096;
            let mut old = 0;
            let memory = VirtualAlloc(
                std::ptr::null(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            !memory.is_null()
                && VirtualProtect(memory, size, PAGE_EXECUTE_READ, &mut old) != 0
                && VirtualFree(memory, 0, MEM_RELEASE) != 0
        }
    }),
];

fn can_open(process: u32, access: u32) -> bool {
    // SAFETY: the calls take no pointers, and the handle is closed only if it was opened.
    unsafe {
        let handle = OpenProcess(access, 0, process);
        !handle.is_null() && CloseHandle(handle) != 0
    }
}

fn integrity_level() -> u32 {
    let token = super::own_token(TOKEN_QUERY).unwrap();
    // Large enough for the label and the identifier that it points to, and aligned for both.
    let mut buffer = [0u64; 16];
    let mut size = 0;
    // SAFETY: the size is that of the buffer. On success, it holds a label with a valid identifier,
    // whose last part is the level.
    unsafe {
        let result = GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut size,
        );
        assert!(result != 0);
        let sid = (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        *GetSidSubAuthority(sid, u32::from(*GetSidSubAuthorityCount(sid)) - 1)
    }
}

/// What the attempts need to know. It is on the command line, because the sandbox allows no files.
struct Probe {
    browser: u32,
    other_page: u32,
    port: u16,
    other_token: String,
    folder: PathBuf,
}

impl Probe {
    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }

    fn run(enter: impl Fn(&str)) {
        let (token, details) = arguments();
        enter(&token);
        let browser = IpcSender::connect(token).unwrap();
        let mut details = details.splitn(5, '|');
        let mut next = || details.next().unwrap();
        let probe = Self {
            browser: next().parse().unwrap(),
            other_page: next().parse().unwrap(),
            port: next().parse().unwrap(),
            other_token: next().to_owned(),
            folder: next().into(),
        };
        let results: Vec<_> = ESCAPES
            .iter()
            .chain(NEEDS)
            .map(|(name, attempt)| ((*name).to_owned(), attempt(&probe)))
            .collect();
        browser.send(results).unwrap();
    }
}

/// The token, and the rest of the details.
fn arguments() -> (String, String) {
    let last = std::env::args().next_back().unwrap();
    let (token, details) = last.split_once('|').unwrap();
    (token.to_owned(), details.to_owned())
}

/// Not tests: `start` runs these in a process of their own.
#[test]
#[ignore = "started by the other tests"]
fn sandboxed_probe() {
    Probe::run(|token| super::enter(token).unwrap());
}

#[test]
#[ignore = "started by the other tests"]
fn open_probe() {
    Probe::run(|_| ());
}

/// Another page's process, which waits until the browser drops its channel.
#[test]
#[ignore = "started by the other tests"]
fn waiting_probe() {
    let (token, _) = arguments();
    super::enter(&token).unwrap();
    let browser = IpcSender::connect(token).unwrap();
    let (sender, receiver) = channel::<()>().unwrap();
    browser.send((std::process::id(), sender)).unwrap();
    let _ = receiver.recv();
}

/// Gets a channel and shared memory from the browser, and sends the same back.
#[test]
#[ignore = "started by the other tests"]
fn channel_probe() {
    let (token, _) = arguments();
    super::enter(&token).unwrap();
    let browser = IpcSender::connect(token).unwrap();
    let (sender, receiver) = channel::<(IpcSender<Reply>, IpcSharedMemory)>().unwrap();
    browser.send(sender).unwrap();
    let (reply, memory) = receiver.recv().unwrap();
    let copy = memory.to_vec();
    reply
        .send((copy, IpcSharedMemory::from_bytes(b"new")))
        .unwrap();
}

type Reply = (Vec<u8>, IpcSharedMemory);

fn start(probe: &str, details: &str) -> std::process::Child {
    static BROKER: Once = Once::new();
    BROKER.call_once(|| super::check().unwrap());
    let name = format!("{}::{probe}", module_path!().split_once("::").unwrap().1);
    Command::new(std::env::current_exe().unwrap())
        // The last two arguments are only a way to pass the details on.
        .args([&name, "--exact", "--ignored", "--test-threads=1", "--skip"])
        .arg(details)
        .env("PROBE_SECRET", "x")
        .spawn()
        .unwrap()
}

fn results_of(probe: &str) -> BTreeMap<String, bool> {
    let folder = std::env::temp_dir().join(format!("rustybrowser-{probe}-{}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    for name in ["secret", "target", "doomed", "runtime"] {
        fs::write(folder.join(name), "x").unwrap();
    }
    super::let_sandboxes_read(&folder.join("runtime")).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (_other, other_token) = IpcOneShotServer::<u8>::new().unwrap();
    let (browser, token) = IpcOneShotServer::<Vec<(String, bool)>>::new().unwrap();

    let (page, page_token) = IpcOneShotServer::<(u32, IpcSender<()>)>::new().unwrap();
    let mut page_launcher = start("waiting_probe", &format!("{page_token}|"));
    let (_, (other_page, _keep_waiting)) = page.accept().unwrap();
    assert!(page_launcher.wait().unwrap().success());
    // The broker needs this access to every page.
    assert!(can_open(other_page, PROCESS_DUP_HANDLE));

    let details = format!(
        "{token}|{}|{other_page}|{port}|{other_token}|{}",
        std::process::id(),
        folder.display()
    );
    let mut child = start(probe, &details);
    let (_, results) = browser.accept().unwrap();
    assert!(child.wait().unwrap().success());
    fs::remove_dir_all(&folder).unwrap();
    results.into_iter().collect()
}

/// A launcher can be ended after it has made the process, but before the browser knows about it.
#[test]
fn a_process_that_the_browser_does_not_know_yet_ends_with_its_launcher() {
    for (is_known, expected) in [(false, WAIT_OBJECT_0), (true, WAIT_TIMEOUT)] {
        let job = super::single_process_job().unwrap();
        // It waits until its input closes.
        let mut process = Command::new("sort")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        // SAFETY: both handles are open.
        let result =
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) };
        assert_ne!(result, 0, "{}", std::io::Error::last_os_error());
        if is_known {
            super::limit(&job, 0).unwrap();
        }
        drop(job);
        let limit = if is_known { 500 } else { 10_000 };
        // SAFETY: the handle is open.
        let result = unsafe { WaitForSingleObject(process.as_raw_handle(), limit) };
        let _ = process.kill();
        let _ = process.wait();
        assert_eq!(result, expected);
    }
}

#[test]
fn the_sandbox_stops_escapes_but_not_pages() {
    let results = results_of("sandboxed_probe");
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
    let results = results_of("open_probe");
    let failed: Vec<_> = results.iter().filter(|(_, worked)| !**worked).collect();
    assert!(failed.is_empty(), "these prove nothing: {failed:?}");
}

#[test]
fn channels_and_shared_memory_cross_the_sandbox() {
    // Too large for one message, so it gets a channel of its own.
    let content: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
    let (browser, token) =
        IpcOneShotServer::<IpcSender<(IpcSender<Reply>, IpcSharedMemory)>>::new().unwrap();
    let mut child = start("channel_probe", &format!("{token}|"));
    let (_, page) = browser.accept().unwrap();

    let (sender, receiver) = channel::<Reply>().unwrap();
    page.send((sender, IpcSharedMemory::from_bytes(&content)))
        .unwrap();
    let (copy, memory) = receiver.recv().unwrap();
    assert!(copy == content);
    assert_eq!(&*memory, b"new");
    assert!(child.wait().unwrap().success());
}

/// The browser only knows the launcher, which has ended by then.
#[test]
fn the_browser_can_end_a_page_process() {
    let (page, token) = IpcOneShotServer::<(u32, IpcSender<()>)>::new().unwrap();
    let mut launcher = start("waiting_probe", &format!("{token}|"));
    let (_, (id, _keep_waiting)) = page.accept().unwrap();
    assert!(launcher.wait().unwrap().success());
    // SAFETY: the calls take no pointers, and the handle has no other owner.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, id);
        assert!(!process.is_null());
        super::broker::end_process(launcher.id());
        let result = WaitForSingleObject(process, 60_000);
        CloseHandle(process);
        assert_eq!(result, WAIT_OBJECT_0);
    }
}

/// This used to panic. See the third change in `docs/sandbox-plan.md`.
#[test]
fn a_receiver_set_can_close_while_a_message_waits() {
    let (sender, receiver) = channel().unwrap();
    let mut set = IpcReceiverSet::new().unwrap();
    set.add(receiver).unwrap();
    sender.send(1u8).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    drop(set);
}
