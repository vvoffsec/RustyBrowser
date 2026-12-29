//! Linux and macOS: the connection is a pair of sockets without a name. The vault gets one of
//! them as its standard input, which is the only open file it inherits.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{Connection, TIME_TO_FINISH, VARIABLE, Vault};
use crate::{Error, Result, harden};

pub type Stream = UnixStream;

/// What the vault needs to find its files, show windows and speak the person's language.
/// Everything else stays out, above all what makes a program load more code, such as `LD_PRELOAD`,
/// `DYLD_INSERT_LIBRARIES` or `GTK_MODULES`.
const ENVIRONMENT: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY",
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TMPDIR",
    "USER",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_CONFIG_HOME",
    "XDG_CURRENT_DESKTOP",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
];

/// How long a vault goes on without a browser. It may still have requests to finish, such as
/// saving a sign-in just before the browser closed.
const TIME_WITHOUT_BROWSER: Duration = Duration::from_secs(5);

/// The running vault. Dropping it ends the vault.
#[derive(Debug)]
pub struct Child(std::process::Child);

impl Child {
    pub fn id(&self) -> u32 {
        self.0.id()
    }

    /// Waits for the vault to end, but not longer than `limit`. True if it has ended.
    pub fn wait(&mut self, limit: Duration) -> Result<bool> {
        let start = Instant::now();
        while self.0.try_wait()?.is_none() {
            if start.elapsed() >= limit {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(5));
        }
        Ok(true)
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if !self.wait(TIME_TO_FINISH).unwrap_or(false) {
            // Nothing breaks: files are replaced as a whole or not at all.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub fn start(program: &Path) -> Result<Vault> {
    // A debugger can follow into every process that this one starts, and stay there.
    if harden::is_debugged()? {
        return Err(Error::Refused("the browser is being debugged"));
    }
    let (own, others) = UnixStream::pair()?;
    let environment = ENVIRONMENT
        .iter()
        .filter_map(|name| Some((*name, std::env::var_os(name)?)));
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(environment)
        .env(VARIABLE, "stdin")
        .current_dir("/")
        .stdin(OwnedFd::from(others))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // With this, Rust uses fork and then exec, and not `posix_spawn` or anything else that shares
    // the browser's memory. So what the new process does to itself doesn't change the browser.
    // SAFETY: the functions only make system calls that are allowed between fork and exec. They
    // don't allocate or take locks.
    unsafe {
        command.pre_exec(|| {
            harden::close_until_exec()?;
            close_other_files()
        })
    };
    let child = Child(command.spawn()?);
    Ok(Vault {
        connection: Connection::new(own.try_clone()?, own),
        child,
    })
}

/// Makes everything but the standard files close when the vault's program starts. Rust opens
/// files that way already, but C libraries in the browser may not. They can't be closed right
/// here, as Rust still needs one of them to report a failed start.
#[cfg(target_os = "linux")]
fn close_other_files() -> io::Result<()> {
    let (first, last, flags): (libc::c_uint, _, _) =
        (3, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC);
    // SAFETY: the call takes three unsigned numbers and no pointers. It needs Linux 5.11, and
    // the vault doesn't start without it.
    if unsafe { libc::syscall(libc::SYS_close_range, first, last, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn close_other_files() -> io::Result<()> {
    // SAFETY: takes nothing, and only asks the system for a number.
    for file in 3..unsafe { libc::getdtablesize() } {
        // SAFETY: reading the flags of a file that may not be open is harmless.
        let flags = unsafe { libc::fcntl(file, libc::F_GETFD) };
        if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            // SAFETY: the file is open, and only this process, which is about to be replaced,
            // sees the change.
            if unsafe { libc::fcntl(file, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

pub fn connect(_value: &str) -> Result<Connection> {
    let stdin = io::stdin();
    // The copy is made so that no other program can inherit it.
    let stream = UnixStream::from(stdin.as_fd().try_clone_to_owned()?);
    // Fails for anything but a connected socket of this kind.
    if !stream.peer_addr().is_ok_and(|name| name.is_unnamed()) {
        return Err(Error::Refused("there is no connection to the browser"));
    }

    // So that nothing reads messages by accident.
    let nothing = File::open("/dev/null")?;
    // SAFETY: both are open files. The standard input stays open, only with other contents.
    if unsafe { libc::dup2(nothing.as_raw_fd(), stdin.as_raw_fd()) } < 0 {
        return Err(io::Error::last_os_error().into());
    }

    let watched = stream.try_clone()?;
    thread::Builder::new().spawn(move || end_without_browser(&watched))?;
    Ok(Connection::new(stream.try_clone()?, stream))
}

/// Ends the vault a while after the browser is gone, even if it waits for the person or hangs.
fn end_without_browser(stream: &UnixStream) {
    if wait_until_closed(stream).is_ok() {
        thread::sleep(TIME_WITHOUT_BROWSER);
        // SAFETY: always allowed. Unlike a normal exit, it can't wait for a thread that hangs.
        unsafe { libc::_exit(0) };
    }
}

/// Waits for the other side to close, without taking its messages.
#[cfg(target_os = "linux")]
fn wait_until_closed(stream: &UnixStream) -> io::Result<()> {
    let mut files = [libc::pollfd {
        fd: stream.as_raw_fd(),
        // Closing is always reported, so there is nothing to ask for.
        events: 0,
        revents: 0,
    }];
    loop {
        // SAFETY: the pointer and the length are those of a list with one entry.
        if unsafe { libc::poll(files.as_mut_ptr(), 1, -1) } > 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_until_closed(stream: &UnixStream) -> io::Result<()> {
    use std::os::fd::FromRawFd;

    // SAFETY: takes nothing and returns a new file, or -1.
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the file was just made, and nothing else owns it.
    let queue = unsafe { OwnedFd::from_raw_fd(queue) };
    let mut event = libc::kevent {
        ident: stream.as_raw_fd() as libc::uintptr_t,
        filter: libc::EVFILT_READ,
        // Reports each change once, so messages that wait to be read don't keep this busy.
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let mut changes = 1;
    loop {
        let list = &raw mut event;
        // SAFETY: both lists are the same single entry, which the system reads before it writes.
        // No time limit is given.
        let count =
            unsafe { libc::kevent(queue.as_raw_fd(), list, changes, list, 1, std::ptr::null()) };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        } else if count > 0 {
            if event.flags & libc::EV_ERROR != 0 {
                return Err(io::Error::from_raw_os_error(event.data as i32));
            }
            if event.flags & libc::EV_EOF != 0 {
                return Ok(());
            }
        }
        // The first call has registered it, even if it was interrupted after that.
        changes = 0;
    }
}

pub fn own_and_parent_program() -> Result<(PathBuf, PathBuf)> {
    // SAFETY: always succeeds. If the browser has ended, this is a system process instead.
    let parent = unsafe { libc::getppid() };
    Ok((
        program(std::process::id() as libc::pid_t)?,
        program(parent)?,
    ))
}

#[cfg(target_os = "linux")]
fn program(process: libc::pid_t) -> Result<PathBuf> {
    // After an update, the old file's name has " (deleted)" at the end, but the folder is right.
    Ok(std::fs::read_link(format!("/proc/{process}/exe"))?)
}

#[cfg(not(target_os = "linux"))]
fn program(process: libc::pid_t) -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let mut path = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the pointer and the size are those of the buffer.
    let length =
        unsafe { libc::proc_pidpath(process, path.as_mut_ptr().cast(), path.len() as u32) };
    if length <= 0 {
        return Err(io::Error::last_os_error().into());
    }
    path.truncate(length as usize);
    Ok(OsString::from_vec(path).into())
}

#[cfg(test)]
pub fn connection_for_tests() -> (Connection, UnixStream) {
    let (own, others) = UnixStream::pair().unwrap();
    (Connection::new(own.try_clone().unwrap(), own), others)
}
