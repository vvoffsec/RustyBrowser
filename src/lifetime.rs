//! Makes sure web content processes never outlive the browser, even if it crashes, and that the
//! browser never outlives its window.

use std::time::Duration;

use crate::vault::Vault;

/// Called when the browser closes. Ends the browser if Servo takes longer than `limit` to
/// shut down: it waits for every page to finish, so a page process that hangs could keep the
/// browser running forever. Only the vault saves anything, so nothing else can be lost.
pub fn exit_within(limit: Duration, vault: &'static Vault) {
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        vault.finish();
        std::process::exit(0);
    });
}

/// Called in the browser process before Servo starts. Each request of a page takes about three open
/// files, and systems often allow only 1024 or 256 unless a program asks for more. Without this, a
/// page with a few hundred images can end the browser. Servo only does it without content processes.
#[cfg(unix)]
pub fn allow_many_open_files() {
    // As many as Chrome and Servo ask for.
    const WANTED: libc::rlim_t = 8192;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only use `limit`, which outlives them.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < WANTED {
            limit.rlim_cur = limit.rlim_max.min(WANTED);
            // If this fails, everything but large pages still works.
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// How much memory the computer has, in bytes.
#[cfg(unix)]
pub fn memory() -> Option<u64> {
    // SAFETY: these only read two numbers.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    u64::try_from(pages)
        .ok()?
        .checked_mul(u64::try_from(size).ok()?)
}

/// How much memory the computer has, in bytes.
#[cfg(windows)]
pub fn memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut memory = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `memory` outlives the call and says how large it is.
    let worked = unsafe { GlobalMemoryStatusEx(&mut memory) } != 0;
    worked.then_some(memory.ullTotalPhys)
}

/// Called in the browser process before Servo starts any content process.
///
/// Puts the browser in a job object that Windows ends together with the browser. Content
/// processes join the same job automatically.
#[cfg(windows)]
pub fn tie_children_to_browser() -> std::io::Result<()> {
    use std::io::Error;
    use std::mem::size_of;
    use std::ptr::{from_ref, null};

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    // SAFETY: the pointers are null or point to `limits`, which outlives the calls, and the size
    // passed is the size of `limits`. The job handle is left open on purpose: Windows closes it
    // when the browser exits, and that is what ends the content processes.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null()
            || SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                from_ref(&limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            return Err(Error::last_os_error());
        }
    }
    Ok(())
}

/// Called in the browser process. On other systems, content processes do this for themselves.
#[cfg(unix)]
pub fn tie_children_to_browser() -> std::io::Result<()> {
    Ok(())
}

/// Called in a content process before it connects to the browser: has the system end it together
/// with the browser. Nothing in this process can stop that, because the sandbox doesn't let it
/// change this setting.
///
/// If the browser ended just before this call, connecting to it fails, which ends the process too.
/// The system really watches the thread that started this process. That is the constellation, which
/// runs until the browser closes.
#[cfg(target_os = "linux")]
pub fn exit_with_browser() -> std::io::Result<()> {
    // SAFETY: the call takes no pointers.
    match unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Called in a content process: exits as soon as the browser that started it is gone. A process
/// that a page has taken over can stop this, and macOS has no other way.
#[cfg(target_os = "macos")]
pub fn exit_with_browser() -> std::io::Result<()> {
    use std::os::unix::process::parent_id;

    let browser = parent_id();
    std::thread::Builder::new()
        .name("BrowserWatch".into())
        .spawn(move || {
            // The system gives a process a new parent when its own parent ends.
            while parent_id() == browser {
                std::thread::sleep(Duration::from_millis(500));
            }
            std::process::exit(0);
        })?;
    Ok(())
}

/// Called in a content process. On Windows the job object already covers this.
#[cfg(windows)]
pub fn exit_with_browser() -> std::io::Result<()> {
    Ok(())
}
