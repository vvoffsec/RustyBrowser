//! Tries to read the vault's memory from another program of the same person.
//!
//! The test program starts itself again in different parts: an attacker, which starts its victims
//! and tries the same things on each. One is open, which proves that an attempt would work if it
//! weren't for the protection, and one has protected itself. A third hasn't done that yet, but was
//! started so that it's closed from its first moment, where the system offers that. The attacker
//! is the parent of its victims, because Ubuntu lets nobody else debug a program ("yama").
//!
//! On Linux, another test holds a start in the middle, when the new process is still a copy of the
//! program that starts it.

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

use rustybrowser_vault::harden::{SecretMemory, protect_process};
use rustybrowser_vault::launch::{self, Vault};

const PART: &str = "MEMORY_TEST_PART";
/// The copy of this program that a system closes from the start, if there is one.
const CLOSED_COPY: &str = "MEMORY_TEST_CLOSED_COPY";
/// The copy of this program whose start is held in the middle.
#[cfg(target_os = "linux")]
const COPY_TO_START: &str = "MEMORY_TEST_COPY_TO_START";
/// Set by `launch::start`.
const VAULT: &str = "RUSTYBROWSER_VAULT_CONNECTION";
const CONTENTS: [u8; 32] = *b"not a real secret, just for test";

/// Every test calls this first. In a program that `launch::start` has started, it never returns.
/// That program protects itself only when it's asked to.
fn play_the_vault() {
    static ONLY_ONE: Mutex<()> = Mutex::new(());
    if env::var_os(VAULT).is_none() {
        return;
    }
    let _guard = ONLY_ONE.lock();
    let Ok(connection) = launch::connect() else {
        std::process::exit(1);
    };
    // Not `SecretMemory`, so that it's certain that nothing else has closed this process.
    let contents = Box::new(CONTENTS);
    let address = contents.as_ptr().addr().to_string();
    connection.send(address.as_bytes()).unwrap();
    while let Ok(Some(_)) = connection.receive() {
        let result = format!("{:?}", protect_process());
        connection.send(result.as_bytes()).unwrap();
    }
    assert_eq!(*contents, CONTENTS);
    std::process::exit(0);
}

#[test]
fn other_programs_cannot_reach_a_protected_process() {
    play_the_vault();
    let output = run("attacker");
    print!("{}", output.text);
    assert!(output.succeeded, "{}", output.text);
    assert!(output.text.contains("all attempts made"));
}

#[test]
fn reading_past_either_end_stops_the_program() {
    play_the_vault();
    for part in ["past the end", "before the start"] {
        let output = run(part);
        assert!(output.text.contains("about to touch"), "{}", output.text);
        assert!(!output.text.contains("touched it"), "{part}: no guard");
        assert!(output.stopped_by_memory_fault, "{part}: {}", output.text);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn works_when_nothing_may_be_locked() {
    play_the_vault();
    let output = run("no locking");
    assert!(output.succeeded, "{}", output.text);
    assert!(output.text.contains("works unlocked"));
}

/// In both installations of `docs/vault.md`: one that the person can't read, and an ordinary one.
#[cfg(target_os = "linux")]
#[test]
fn a_vault_that_is_starting_is_closed_too() {
    play_the_vault();
    for ordinary in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        let copy = system::copy(folder.path(), ordinary);
        let part = if ordinary {
            "start ordinary"
        } else {
            "start unreadable"
        };
        copy.hold();
        let mut attacker = command(part);
        attacker.env(COPY_TO_START, &copy.path);
        system::drop_rights(&mut attacker);
        let mut attacker = attacker
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(attacker.stdout.take().unwrap()).lines();
        let mut next = |expected: &str| {
            let line = output
                .by_ref()
                .map_while(Result::ok)
                .inspect(|line| println!("{line}"))
                .find(|line| line == expected);
            assert!(
                line.is_some(),
                "{part}: the attacker never said: {expected}"
            );
        };
        next("starting it");
        copy.wait_until_wanted();
        writeln!(attacker.stdin.take().unwrap(), "it waits").unwrap();
        next("tried everything before its program ran");
        copy.let_go();
        next("tried everything");
        assert!(attacker.wait().unwrap().success(), "{part}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn nothing_starts_while_it_is_debugged() {
    play_the_vault();
    let output = run("debugger");
    print!("{}", output.text);
    assert!(output.succeeded, "{}", output.text);
    assert!(output.text.contains("all attempts made"));
}

/// The Hardened Runtime is part of the signature, so this needs a signed copy to compare with.
#[cfg(target_os = "macos")]
#[test]
fn a_missing_signature_is_noticed() {
    play_the_vault();
    let folder = tempfile::tempdir().unwrap();
    let Some(signed) = system::closed_copy(folder.path()) else {
        eprintln!("SKIPPED, codesign isn't there");
        return;
    };
    for (program, complains) in [(system::own_program(), true), (signed, false)] {
        let output = Command::new(program)
            .args(["helper", "--exact", "--nocapture"])
            .env(PART, "protect")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(text.contains("Hardened Runtime"), complains, "{text}");
        let starts = !complains || cfg!(debug_assertions);
        assert_eq!(output.status.success(), starts, "{text}");
    }
}

/// Does nothing in a normal run. In a program that the tests above start, plays its part.
#[test]
fn helper() {
    play_the_vault();
    let Ok(part) = env::var(PART) else { return };
    match part.as_str() {
        "attacker" => attack(),
        "open" => be_attacked(false),
        "protected" => be_attacked(true),
        "past the end" => touch(1, |start, _| start.wrapping_add(CONTENTS.len())),
        // The secret is at the end of its page. No system here has pages of more than 64 KB.
        "before the start" => touch(64 * 1024, |start, step| start.wrapping_sub(step)),
        #[cfg(target_os = "linux")]
        "no locking" => system::use_memory_without_locking(),
        #[cfg(target_os = "linux")]
        "start unreadable" => attack_the_start(false),
        #[cfg(target_os = "linux")]
        "start ordinary" => attack_the_start(true),
        #[cfg(target_os = "linux")]
        "debugger" => system::debug_those_who_start(),
        #[cfg(target_os = "linux")]
        "browser" => system::start_when_told(|| {
            launch::start(std::path::Path::new("/proc/self/exe")).map(|_| ())
        }),
        #[cfg(target_os = "linux")]
        "vault" => system::start_when_told(protect_process),
        #[cfg(target_os = "macos")]
        "debugger" => system::debug(),
        #[cfg(target_os = "macos")]
        "protect" => protect_process().unwrap(),
        _ => panic!("unknown part"),
    }
}

/// Reads up to `count` bytes outside of a secret, which has to end the program.
fn touch(count: usize, address: impl Fn(*const u8, usize) -> *const u8) {
    let memory = SecretMemory::new(CONTENTS.len());
    println!("about to touch");
    for step in 1..=count {
        // SAFETY: none, on purpose: this is the mistake that the guard pages catch.
        unsafe { address(memory.as_ptr(), step).read_volatile() };
    }
    println!("touched it");
}

/// This program again, playing `part`.
fn command(part: &str) -> Command {
    let mut command = Command::new(system::program_for(part));
    command
        .args(["helper", "--exact", "--nocapture"])
        .env(PART, part);
    command
}

struct Output {
    text: String,
    succeeded: bool,
    stopped_by_memory_fault: bool,
}

fn run(part: &str) -> Output {
    let folder = tempfile::tempdir().unwrap();
    let mut command = command(part);
    if let Some(copy) = system::closed_copy(folder.path()) {
        command.env(CLOSED_COPY, copy);
    }
    system::drop_rights(&mut command);
    let output = command.stdin(Stdio::null()).output().unwrap();
    Output {
        text: format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
        succeeded: output.status.success(),
        stopped_by_memory_fault: system::is_memory_fault(output.status),
    }
}

fn be_attacked(protected: bool) {
    let mut secret = SecretMemory::new(CONTENTS.len());
    secret.copy_from_slice(&CONTENTS);
    if protected {
        protect_process().unwrap();
    }
    // A thread that starts after the protection, to attack as well.
    std::thread::spawn(|| {
        loop {
            std::thread::park();
        }
    });
    system::check_from_inside(protected);

    println!("\nready {}", secret.as_ptr().addr());
    std::io::stdout().flush().unwrap();
    // Until the attacker is done.
    let _ = std::io::stdin().read(&mut [0]);
    assert_eq!(*secret, CONTENTS);
}

/// What to attack: a process, and where it has `CONTENTS`.
#[derive(Clone, Copy)]
struct Target {
    pid: u32,
    // On macOS, getting as far as reading isn't tried.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    address: usize,
}

struct Victim {
    process: Child,
    target: Target,
}

impl Victim {
    fn start(part: &str) -> Self {
        let mut process = command(part)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let address = output
            .lines()
            .find_map(|line| Some(line.unwrap().strip_prefix("ready ")?.parse().unwrap()))
            .unwrap_or_else(|| panic!("the {part} victim didn't start"));
        let target = Target {
            pid: process.id(),
            address,
        };
        Self { process, target }
    }
}

impl Drop for Victim {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Starts a victim the way the browser starts the vault.
fn launch_victim(program: &std::path::Path) -> (Vault, Target) {
    let vault = launch::start(program).unwrap();
    let address = answer(&vault).parse().unwrap();
    let target = Target {
        pid: vault.child.id(),
        address,
    };
    (vault, target)
}

fn answer(vault: &Vault) -> String {
    let answer = vault.connection.receive().unwrap();
    String::from_utf8(answer.expect("the victim has ended").to_vec()).unwrap()
}

fn attack() {
    system::prepare_attacker();
    let open = Victim::start("open");
    let protected = Victim::start("protected");
    compare(open.target, protected.target, "protected");

    // On macOS the signature does this, and the victim above has it.
    if !cfg!(target_os = "macos")
        && let Some(program) = env::var_os(CLOSED_COPY).map(PathBuf::from)
    {
        let (vault, target) = launch_victim(&program);
        compare(open.target, target, "from the start");
        // It can still protect itself, although much of that is done.
        vault.connection.send(b"protect").unwrap();
        assert_eq!(answer(&vault), "Ok(())");
        compare(open.target, target, "from the start, then protected");
        system::check_the_rest(target);
    }
    system::check_the_rest(protected.target);
    println!("all attempts made");
}

/// Starts a vault whose program can't be opened until the test lets go of it.
#[cfg(target_os = "linux")]
fn attack_the_start(ordinary: bool) {
    system::prepare_attacker();
    let open = Victim::start("open");
    let program = PathBuf::from(env::var_os(COPY_TO_START).unwrap());
    // Until its own program runs, the vault is a copy of this process, with this in it.
    let contents = Box::new(CONTENTS);
    println!("\nstarting it");
    let start = std::thread::spawn(move || launch_victim(&program));
    std::io::stdin().read_line(&mut String::new()).unwrap();
    let target = Target {
        pid: system::other_child(open.target.pid),
        address: contents.as_ptr().addr(),
    };
    compare(open.target, target, "before its program runs");
    println!("\ntried everything before its program ran");

    let (vault, target) = start.join().unwrap();
    assert_eq!(*contents, CONTENTS);
    if ordinary {
        // The gap that `docs/vault.md` tells installers to close.
        println!(
            "open until it protects itself: {:?}",
            system::attempts(target)
        );
    } else {
        compare(open.target, target, "from the start");
    }
    vault.connection.send(b"protect").unwrap();
    assert_eq!(answer(&vault), "Ok(())");
    compare(open.target, target, "once it has protected itself");
    println!("\ntried everything");
}

/// Tries everything on both, of which only the first may let it happen.
fn compare(open: Target, closed: Target, how: &str) {
    let (without, with) = (system::attempts(open), system::attempts(closed));
    for ((name, worked_without), (_, worked_with)) in without.into_iter().zip(with) {
        if let Some(reason) = system::why_not_protected(name) {
            println!("{how}: {name}: SKIPPED, {reason}");
            continue;
        }
        assert!(
            !worked_with,
            "{how}: {name}: worked in spite of the protection"
        );
        if worked_without {
            println!("{how}: {name}: refused, and works without protection");
        } else if let Some(reason) = system::why_nothing_works() {
            println!("{how}: {name}: SKIPPED, refused without protection too: {reason}");
        } else {
            panic!("{name}: doesn't work without protection either, so this proves nothing");
        }
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::fs::{File, read_to_string};
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, PermissionsExt};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitStatus, Stdio};
    use std::ptr::null_mut;
    use std::time::{Duration, Instant};

    use rustybrowser_vault::harden::{SecretMemory, keys_may_be_swapped};
    use rustybrowser_vault::{Error, Result};

    use super::{CONTENTS, Target, command};

    /// Only a failure takes this long. Less than the kernel's limit for a lease.
    const PLENTY: Duration = Duration::from_secs(30);
    /// Which signal tells about a lease. `libc` lacks this one.
    const F_SETSIG: libc::c_int = 10;

    /// Works even after giving up the right to look into the folder that the program is in.
    pub fn program_for(_part: &str) -> &'static str {
        "/proc/self/exe"
    }

    /// A copy that may be run but not read, as `docs/vault.md` asks of installers.
    pub fn closed_copy(folder: &Path) -> Option<PathBuf> {
        Some(copy(folder, false).path)
    }

    /// A copy of this program, which can keep others from opening it for a while.
    pub struct Copy {
        pub path: PathBuf,
        file: File,
    }

    pub fn copy(folder: &Path, ordinary: bool) -> Copy {
        let path = folder.join("copy");
        std::fs::copy("/proc/self/exe", &path).unwrap();
        // While it may still be read.
        let file = File::open(&path).unwrap();
        // SAFETY: only returns a number.
        let mode = match (ordinary, unsafe { libc::geteuid() }) {
            (true, _) => 0o755,
            // As installed: owned by root, and the attacker is somebody else.
            (false, 0) => 0o711,
            // Not even by its owner, who is the attacker here.
            (false, _) => 0o111,
        };
        std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
        std::fs::set_permissions(folder, PermissionsExt::from_mode(0o755)).unwrap();
        Copy { path, file }
    }

    /// With a "lease", the kernel makes everyone who opens the file wait, and `execve` too, until
    /// its holder lets go, or for 45 seconds.
    impl Copy {
        pub fn hold(&self) {
            // Another test may start a program just now, which has this file open for a moment.
            let start = Instant::now();
            // The usual signal would end this program, and this one is ignored.
            while !(self.control(F_SETSIG, libc::SIGURG).is_ok()
                && self.control(libc::F_SETLEASE, libc::F_WRLCK).is_ok())
            {
                assert!(start.elapsed() < PLENTY, "{}", io::Error::last_os_error());
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        pub fn wait_until_wanted(&self) {
            let start = Instant::now();
            while self.control(libc::F_GETLEASE, 0).unwrap() == libc::F_WRLCK {
                assert!(start.elapsed() < PLENTY, "nobody opens the program");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        pub fn let_go(&self) {
            self.control(libc::F_SETLEASE, libc::F_UNLCK).unwrap();
        }

        fn control(&self, request: libc::c_int, value: libc::c_int) -> io::Result<libc::c_int> {
            // SAFETY: the file is open, and these requests take a number.
            let result = unsafe { libc::fcntl(self.file.as_raw_fd(), request, value) };
            if result < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(result)
            }
        }
    }

    /// The child of this process that isn't `known`.
    pub fn other_child(known: u32) -> u32 {
        let own = format!(" {} ", std::process::id());
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().to_str()?.parse().ok())
            .find(|pid| {
                // After the name, which is in brackets, come the state and the parent.
                let stat = read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
                let rest = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
                *pid != known && rest.get(2..).is_some_and(|rest| rest.starts_with(&own))
            })
            .expect("nothing is starting")
    }

    pub fn start_when_told(start: impl FnOnce() -> Result<()>) {
        println!("\nready");
        io::stdin().read_line(&mut String::new()).unwrap();
        let answer = match start() {
            Ok(()) => "started",
            Err(Error::Refused(_)) => "refused",
            Err(_) => "failed",
        };
        println!("\n{answer}");
    }

    /// A browser that starts the vault, and a vault that starts, both with and without a debugger.
    pub fn debug_those_who_start() {
        prepare_attacker();
        for (part, debugged) in [
            ("browser", false),
            ("browser", true),
            ("vault", false),
            ("vault", true),
        ] {
            if debugged && let Some(reason) = why_nothing_works() {
                println!("debugging the {part}: SKIPPED, {reason}");
                continue;
            }
            let mut process = command(part)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut output = BufReader::new(process.stdout.take().unwrap()).lines();
            assert!(output.any(|line| line.unwrap() == "ready"));
            let pid = process.id() as libc::pid_t;
            if debugged {
                // Only its first thread, and not the one that starts something.
                assert!(attach(pid), "{}", io::Error::last_os_error());
                resume(pid, 0);
            }
            writeln!(process.stdin.take().unwrap(), "go").unwrap();
            while debugged && let Some(signal) = next_stop(pid) {
                resume(pid, signal);
            }
            let expected = if debugged { "refused" } else { "started" };
            let is_expected = output.any(|line| line.unwrap() == expected);
            assert!(is_expected, "{part}, debugged: {debugged}");
            let _ = process.wait();
            println!("{part}, debugged: {debugged}: {expected}");
        }
        println!("all attempts made");
    }

    /// The protection isn't meant to stop root, so as root, continue as "nobody".
    pub fn drop_rights(command: &mut Command) {
        // SAFETY: only returns a number.
        if unsafe { libc::geteuid() } == 0 {
            command.uid(65534).gid(65534).current_dir("/");
        }
    }

    pub fn is_memory_fault(status: ExitStatus) -> bool {
        matches!(status.signal(), Some(libc::SIGSEGV | libc::SIGBUS))
    }

    pub fn check_from_inside(_protected: bool) {}

    pub fn prepare_attacker() {
        // SAFETY: only returns a number.
        assert_ne!(unsafe { libc::geteuid() }, 0, "root may read everything");
    }

    pub fn why_nothing_works() -> Option<&'static str> {
        let scope = read_to_string("/proc/sys/kernel/yama/ptrace_scope").ok()?;
        (scope.trim().parse::<u32>().ok()? >= 2).then_some("yama lets only root debug programs")
    }

    pub fn why_not_protected(_attempt: &str) -> Option<&'static str> {
        None
    }

    pub fn attempts(target: Target) -> Vec<(&'static str, bool)> {
        let pid = target.pid as libc::pid_t;
        vec![
            (
                "reading /proc/<pid>/mem",
                read_file(pid, target.address).is_ok_and(|read| read == CONTENTS),
            ),
            (
                "process_vm_readv",
                read_directly(pid, target.address).is_ok_and(|read| read == CONTENTS),
            ),
            ("attaching a debugger", debug(pid)),
        ]
    }

    pub fn check_the_rest(_protected: Target) {}

    fn read_file(pid: libc::pid_t, address: usize) -> io::Result<[u8; 32]> {
        let mut read = [0; 32];
        File::open(format!("/proc/{pid}/mem"))?.read_exact_at(&mut read, address as u64)?;
        Ok(read)
    }

    fn read_directly(pid: libc::pid_t, address: usize) -> io::Result<[u8; 32]> {
        let mut read = [0; 32];
        let here = libc::iovec {
            iov_base: read.as_mut_ptr().cast(),
            iov_len: read.len(),
        };
        let there = libc::iovec {
            iov_base: address as *mut _,
            iov_len: read.len(),
        };
        // SAFETY: `here` describes `read`. The kernel checks the address in the other process.
        let count = unsafe { libc::process_vm_readv(pid, &here, 1, &there, 1, 0) };
        if count == 32 {
            Ok(read)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn debug(pid: libc::pid_t) -> bool {
        let attached = attach(pid);
        if attached {
            let none = null_mut::<libc::c_void>();
            // SAFETY: this request uses no memory of this process.
            unsafe { libc::ptrace(libc::PTRACE_DETACH, pid, none, none) };
        }
        attached
    }

    /// Attaches to a child, and waits until it has stopped.
    fn attach(pid: libc::pid_t) -> bool {
        let none = null_mut::<libc::c_void>();
        // SAFETY: this request uses no memory of this process.
        let result = unsafe { libc::ptrace(libc::PTRACE_ATTACH, pid, none, none) };
        result == 0 && next_stop(pid).is_some()
    }

    /// Lets a stopped process go on, with a signal that it would have got.
    fn resume(pid: libc::pid_t, signal: libc::c_int) {
        let none = null_mut::<libc::c_void>();
        // SAFETY: this request takes a number in place of the last pointer.
        unsafe {
            libc::ptrace(
                libc::PTRACE_CONT,
                pid,
                none,
                signal as usize as *mut libc::c_void,
            )
        };
    }

    /// The signal that a debugged child stopped for next, or `None` if it has ended.
    fn next_stop(pid: libc::pid_t) -> Option<libc::c_int> {
        let mut status = 0;
        // SAFETY: `status` has room for the answer. The `Child` isn't waited for at the same time.
        let result = unsafe { libc::waitpid(pid, &mut status, 0) };
        (result == pid && libc::WIFSTOPPED(status)).then(|| libc::WSTOPSIG(status))
    }

    pub fn use_memory_without_locking() {
        let use_memory = || {
            let mut memory = SecretMemory::new(32);
            memory.copy_from_slice(&CONTENTS);
            assert_eq!(*memory, CONTENTS);
            let status = read_to_string("/proc/self/status").unwrap();
            let locked = status.lines().find(|line| line.starts_with("VmLck:"));
            !locked.unwrap().contains(" 0 kB")
        };
        let limit = |soft, hard| {
            let limit = libc::rlimit {
                rlim_cur: soft,
                rlim_max: hard,
            };
            // SAFETY: the pointer is to a whole `rlimit`, which is only read.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &limit) }, 0);
        };
        // The vault may raise this one itself. Every system allows at least this much.
        limit(0, 64 * 1024);
        assert!(use_memory(), "the limit wasn't raised");
        assert!(!keys_may_be_swapped());
        limit(0, 0);
        assert!(!use_memory());
        assert!(keys_may_be_swapped(), "nobody can tell the person");
        println!("works unlocked");
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::env;
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitStatus};
    use std::ptr::null_mut;

    use super::{CLOSED_COPY, Target, command};

    const TARGET: &str = "MEMORY_TEST_TARGET";

    pub fn own_program() -> PathBuf {
        env::current_exe().unwrap()
    }

    pub fn program_for(part: &str) -> PathBuf {
        match env::var_os(CLOSED_COPY) {
            Some(copy) if part == "protected" => copy.into(),
            _ => own_program(),
        }
    }

    /// A copy that is signed with the Hardened Runtime, unless this Mac lacks the tool for it.
    pub fn closed_copy(folder: &Path) -> Option<PathBuf> {
        let copy = folder.join("signed");
        std::fs::copy(own_program(), &copy).unwrap();
        let output = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--options", "runtime"])
            .arg(&copy)
            .output()
            .ok()?;
        assert!(output.status.success(), "{output:?}");
        Some(copy)
    }

    pub fn drop_rights(_command: &mut Command) {
        // SAFETY: only returns a number.
        assert_ne!(unsafe { libc::geteuid() }, 0, "run this as a normal user");
    }

    pub fn is_memory_fault(status: ExitStatus) -> bool {
        matches!(status.signal(), Some(libc::SIGSEGV | libc::SIGBUS))
    }

    pub fn check_from_inside(_protected: bool) {}

    pub fn prepare_attacker() {
        println!("System Integrity Protection: {}", is_guarded());
        println!("developer mode: {}", is_for_developers());
    }

    fn says(program: &str, argument: &str, expected: &str) -> bool {
        let output = Command::new(program).arg(argument).output();
        output.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(expected))
    }

    /// False if it's only partly on, or if this can't be found out.
    fn is_guarded() -> bool {
        says("/usr/bin/csrutil", "status", "status: enabled.")
    }

    /// Whether developers may debug programs without being asked.
    fn is_for_developers() -> bool {
        says("/usr/sbin/DevToolsSecurity", "-status", "currently enabled")
    }

    /// Forbidding debuggers works everywhere. The rest is up to the signature, which macOS
    /// enforces only with System Integrity Protection.
    pub fn why_not_protected(attempt: &str) -> Option<&'static str> {
        if attempt != "task_for_pid" {
            None
        } else if env::var_os(CLOSED_COPY).is_none() {
            Some("codesign isn't there to sign the victim")
        } else if !is_guarded() {
            Some("System Integrity Protection isn't fully on, so signatures may not be enforced")
        } else {
            None
        }
    }

    pub fn why_nothing_works() -> Option<&'static str> {
        Some(if is_for_developers() {
            "macOS refuses it in spite of developer mode"
        } else {
            "developer mode is off"
        })
    }

    pub fn attempts(target: Target) -> Vec<(&'static str, bool)> {
        let mut port = 0;
        // SAFETY: `port` can take a port. The rest are numbers.
        #[allow(deprecated)] // In favour of another crate.
        let result = unsafe {
            libc::task_for_pid(libc::mach_task_self(), target.pid as libc::pid_t, &mut port)
        };
        // In a process of its own: a program that tries to debug one that forbids it is ended.
        let debugger = command("debugger")
            .env(TARGET, target.pid.to_string())
            .output()
            .unwrap();
        println!("debugger: {}", debugger.status);
        vec![
            ("task_for_pid", result == libc::KERN_SUCCESS),
            ("attaching a debugger", debugger.status.success()),
        ]
    }

    pub fn debug() {
        let pid = env::var(TARGET).unwrap().parse().unwrap();
        // SAFETY: this request uses no memory of this process.
        let result = unsafe { libc::ptrace(libc::PT_ATTACHEXC, pid, null_mut(), 0) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    pub fn check_the_rest(_protected: Target) {}
}

#[cfg(windows)]
mod system {
    use std::env;
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitStatus};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        ERROR_DYNAMIC_CODE_BLOCKED, ERROR_INVALID_IMAGE_HASH, ERROR_MOD_NOT_FOUND, FreeLibrary,
        HANDLE, INVALID_HANDLE_VALUE, STATUS_ACCESS_VIOLATION,
    };
    use windows_sys::Win32::Security::Cryptography::{
        MS_PLATFORM_CRYPTO_PROVIDER, NCryptFreeObject, NCryptOpenStorageProvider,
    };
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, SE_DEBUG_NAME, SE_TAKE_OWNERSHIP_NAME,
        TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        TOKEN_WRITE_DAC,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{
        DebugActiveProcess, DebugActiveProcessStop, ReadProcessMemory,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        DONT_RESOLVE_DLL_REFERENCES, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, OpenThread, PROCESS_CREATE_PROCESS,
        PROCESS_CREATE_THREAD, PROCESS_DUP_HANDLE, PROCESS_QUERY_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SUSPEND_RESUME,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_OPERATION, PROCESS_VM_READ,
        PROCESS_VM_WRITE, PROCESS_WRITE_DAC, PROCESS_WRITE_OWNER, THREAD_DIRECT_IMPERSONATION,
        THREAD_GET_CONTEXT, THREAD_IMPERSONATE, THREAD_SET_CONTEXT, THREAD_SET_INFORMATION,
        THREAD_SET_THREAD_TOKEN, THREAD_SUSPEND_RESUME, THREAD_TERMINATE, THREAD_WRITE_DAC,
        THREAD_WRITE_OWNER,
    };

    use super::{CONTENTS, Target};

    pub fn program_for(_part: &str) -> PathBuf {
        env::current_exe().unwrap()
    }

    /// `launch` itself closes the vault before it runs, whatever the file is.
    pub fn closed_copy(_folder: &Path) -> Option<PathBuf> {
        env::current_exe().ok()
    }

    pub fn drop_rights(_command: &mut Command) {}

    pub fn is_memory_fault(status: ExitStatus) -> bool {
        status.code() == Some(STATUS_ACCESS_VIOLATION)
    }

    /// GitHub's machines run tests as an administrator, who can switch on the privilege to debug
    /// everything. It's off unless a program turns it on, but children inherit it when it's on, so
    /// turn it off to be sure, and with it the privilege to take over any object. That leaves this
    /// process with the rights of the person, which is what the protection is about.
    pub fn prepare_attacker() {
        let mut token = null_mut();
        let access = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
        // SAFETY: the handle for this process is always valid, and `token` can take a handle.
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) };
        assert_ne!(opened, 0, "{}", io::Error::last_os_error());
        // SAFETY: Windows just gave us this handle, so nobody else owns it.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        for name in [SE_DEBUG_NAME, SE_TAKE_OWNERSHIP_NAME] {
            // One privilege, without the attribute that enables it.
            let mut off = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                ..Default::default()
            };
            // SAFETY: the name is a constant that ends in zero, and `off` is a whole struct for
            // one privilege. The null pointers mean that the old state isn't wanted.
            unsafe {
                let found = LookupPrivilegeValueW(null(), name, &mut off.Privileges[0].Luid);
                assert_ne!(found, 0, "{}", io::Error::last_os_error());
                // Also succeeds if we don't have the privilege at all.
                let set = AdjustTokenPrivileges(
                    token.as_raw_handle(),
                    0,
                    &off,
                    0,
                    null_mut(),
                    null_mut(),
                );
                assert_ne!(set, 0, "{}", io::Error::last_os_error());
            }
        }
    }

    pub fn why_nothing_works() -> Option<&'static str> {
        None
    }

    pub fn why_not_protected(_attempt: &str) -> Option<&'static str> {
        None
    }

    pub fn attempts(target: Target) -> Vec<(&'static str, bool)> {
        let pid = target.pid;
        let mut attempts = vec![("reading memory", read(pid, target.address))];
        for (name, right) in [
            ("process: read memory", PROCESS_VM_READ),
            ("process: write memory", PROCESS_VM_WRITE),
            ("process: change memory", PROCESS_VM_OPERATION),
            ("process: start a thread", PROCESS_CREATE_THREAD),
            ("process: copy its handles", PROCESS_DUP_HANDLE),
            (
                "process: make a child or copy of it",
                PROCESS_CREATE_PROCESS,
            ),
            ("process: halt", PROCESS_SUSPEND_RESUME),
            ("process: all information", PROCESS_QUERY_INFORMATION),
            ("process: change settings", PROCESS_SET_INFORMATION),
            ("process: change the access list", PROCESS_WRITE_DAC),
            ("process: change the owner", PROCESS_WRITE_OWNER),
        ] {
            attempts.push((name, open_process(pid, right).is_some()));
        }
        let threads = threads(pid);
        assert!(threads.len() >= 2, "the victim has threads");
        for (name, right) in [
            ("thread: read registers", THREAD_GET_CONTEXT),
            ("thread: change registers", THREAD_SET_CONTEXT),
            ("thread: change settings", THREAD_SET_INFORMATION),
            ("thread: change its token", THREAD_SET_THREAD_TOKEN),
            ("thread: impersonate", THREAD_IMPERSONATE),
            ("thread: be impersonated", THREAD_DIRECT_IMPERSONATION),
            ("thread: halt", THREAD_SUSPEND_RESUME),
            ("thread: end", THREAD_TERMINATE),
            ("thread: change the access list", THREAD_WRITE_DAC),
            ("thread: change the owner", THREAD_WRITE_OWNER),
        ] {
            // One open thread is enough for an attacker.
            // SAFETY: takes no pointers.
            let any = threads
                .iter()
                .any(|id| own(unsafe { OpenThread(right, 0, *id) }).is_some());
            attempts.push((name, any));
        }
        for (name, right) in [
            ("token: change the default list", TOKEN_ADJUST_DEFAULT),
            ("token: change the access list", TOKEN_WRITE_DAC),
        ] {
            attempts.push((name, open_token(pid, right)));
        }
        attempts.push(("attaching a debugger", debug(pid)));
        attempts
    }

    /// The person can still see that the vault runs, and end it.
    pub fn check_the_rest(protected: Target) {
        let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
        assert!(open_process(protected.pid, rights).is_some());
    }

    /// The limits on foreign code, tried by the victim itself.
    pub fn check_from_inside(protected: bool) {
        let refused = |error: io::Error, expected: u32| {
            assert_eq!(error.raw_os_error(), Some(expected as i32), "{error}");
        };

        // SAFETY: asks for new memory and gives it back.
        unsafe {
            let kind = MEM_RESERVE | MEM_COMMIT;
            let code = VirtualAlloc(null(), 4096, kind, PAGE_EXECUTE_READWRITE);
            let error = io::Error::last_os_error();
            assert_eq!(code.is_null(), protected, "memory for new code");
            if code.is_null() {
                refused(error, ERROR_DYNAMIC_CODE_BLOCKED);
            } else {
                VirtualFree(code, 0, MEM_RELEASE);
            }
        }

        // An unsigned file to load: this program under another name. It's only mapped, not run.
        let folder = tempfile::tempdir().unwrap();
        let unsigned = folder.path().join("unsigned.dll");
        std::fs::copy(env::current_exe().unwrap(), &unsigned).unwrap();
        let loaded = load(&unsigned, DONT_RESOLVE_DLL_REFERENCES);
        assert_eq!(loaded.is_err(), protected, "an unsigned library");
        if let Err(error) = loaded {
            refused(error, ERROR_INVALID_IMAGE_HASH);
        }

        // What Windows Hello and the security chip need has to load all the same. Not every
        // edition of Windows has all of these.
        for name in ["ncrypt.dll", "webauthn.dll", "cryptngc.dll", "PCPKsp.dll"] {
            match load(Path::new(name), LOAD_LIBRARY_SEARCH_SYSTEM32) {
                Err(error) if error.raw_os_error() == Some(ERROR_MOD_NOT_FOUND as i32) => {
                    eprintln!("{name}: SKIPPED, not on this computer");
                }
                result => result.unwrap_or_else(|error| panic!("{name}: {error}")),
            }
        }

        // Its provider loads more of Windows. Without a chip there is another error, which is fine.
        let mut provider = 0;
        // SAFETY: `provider` can take a handle, and the name is a constant that ends in zero.
        let result =
            unsafe { NCryptOpenStorageProvider(&mut provider, MS_PLATFORM_CRYPTO_PROVIDER, 0) };
        eprintln!("security chip, protected {protected}: {result:#x}");
        for blocked in [ERROR_INVALID_IMAGE_HASH, ERROR_DYNAMIC_CODE_BLOCKED] {
            // The same error in the other form that Windows has for errors.
            assert_ne!(result as u32, 0x8007_0000 | blocked);
        }
        if result == 0 {
            // SAFETY: the handle was just opened, and isn't used afterwards.
            unsafe { NCryptFreeObject(provider) };
        }
    }

    fn load(path: &Path, flags: u32) -> io::Result<()> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: the path ends in zero. Only libraries of Windows get to run code.
        unsafe {
            let library = LoadLibraryExW(path.as_ptr(), null_mut(), flags);
            if library.is_null() {
                return Err(io::Error::last_os_error());
            }
            FreeLibrary(library);
        }
        Ok(())
    }

    /// Takes a handle that Windows just made.
    fn own(handle: HANDLE) -> Option<OwnedHandle> {
        // SAFETY: the callers pass new handles, which nobody else owns.
        (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn open_process(pid: u32, rights: u32) -> Option<OwnedHandle> {
        // SAFETY: takes no pointers.
        own(unsafe { OpenProcess(rights, 0, pid) })
    }

    fn open_token(pid: u32, rights: u32) -> bool {
        // Refused until the vault has closed its token.
        let Some(process) = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
            return false;
        };
        let mut token = null_mut();
        // SAFETY: the process handle is open, and `token` can take a handle.
        let opened = unsafe { OpenProcessToken(process.as_raw_handle(), rights, &mut token) };
        opened != 0 && own(token).is_some()
    }

    fn read(pid: u32, address: usize) -> bool {
        let Some(process) = open_process(pid, PROCESS_VM_READ) else {
            return false;
        };
        let mut read = [0_u8; 32];
        // SAFETY: `read` has room for its size. Windows checks the address in the other process.
        let result = unsafe {
            ReadProcessMemory(
                process.as_raw_handle(),
                address as *const c_void,
                read.as_mut_ptr().cast(),
                read.len(),
                null_mut(),
            )
        };
        result != 0 && read == CONTENTS
    }

    fn debug(pid: u32) -> bool {
        // SAFETY: neither call takes pointers.
        unsafe { DebugActiveProcess(pid) != 0 && DebugActiveProcessStop(pid) != 0 }
    }

    fn threads(pid: u32) -> Vec<u32> {
        // SAFETY: takes no pointers.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        assert_ne!(snapshot, INVALID_HANDLE_VALUE);
        let snapshot = own(snapshot).unwrap();
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = Vec::new();
        // SAFETY: the snapshot is open, and `entry` is whole and says its size.
        let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                found.push(entry.th32ThreadID);
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        found
    }
}
