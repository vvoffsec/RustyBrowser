//! macOS. The system itself guards the memory of processes: reading it takes the target's "task
//! port", which a program without administrator rights gets only if Apple's debugger entitlement
//! or the target's own signature allows it, or the person agrees to debugging.
//!
//! The Hardened Runtime, a flag in the signature of the program, adds what code can't do for
//! itself: from the very start of the process, no debugger attaches (unless the signature has the
//! `get-task-allow` entitlement, which releases mustn't have), `DYLD_INSERT_LIBRARIES` and similar
//! variables are ignored, libraries of other signers don't load, and memory can't become code.
//! A build without a paid certificate can have it too: `codesign --sign - --options runtime`
//! makes an ad hoc signature with the flag. It is weaker in one way: an ad hoc signature names no
//! signer, so anybody can change the program and sign it again. It also can't be notarized. The
//! library check then refuses all libraries but Apple's, which suits a program that is one file.
//!
//! Someone who starts the process is out of reach here: they could start a changed copy.

use std::ffi::c_void;
use std::io;
use std::ptr::{NonNull, null_mut};

use crate::{Error, Result};

pub fn page_size() -> usize {
    // SAFETY: only asks for a number.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// Maps `length` zeroed bytes between two guard pages, and returns the start of the first guard.
pub fn map(length: usize, page: usize) -> Option<NonNull<u8>> {
    let whole = length + 2 * page;
    // SAFETY: asks for a new mapping, away from all existing ones.
    let mapping = unsafe {
        libc::mmap(
            null_mut(),
            whole,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if mapping == libc::MAP_FAILED {
        return None;
    }
    // SAFETY: the middle is `length` bytes of our own mapping, which nothing uses yet.
    unsafe {
        let middle = mapping.byte_add(page);
        if libc::mprotect(middle, length, libc::PROT_READ | libc::PROT_WRITE) != 0 {
            libc::munmap(mapping, whole);
            return None;
        }
        super::lock(middle, length);
        // The kernel wipes locked pages when the process ends without wiping them, in a crash.
        libc::madvise(middle, length, libc::MADV_ZERO_WIRED_PAGES);
    }
    NonNull::new(mapping.cast())
}

/// # Safety
/// `mapping` comes from `map` with the same `length` and `page`, and isn't used afterwards.
pub unsafe fn unmap(mapping: NonNull<u8>, length: usize, page: usize) {
    // SAFETY: the caller promises that this is a whole mapping that nothing uses.
    unsafe { libc::munmap(mapping.as_ptr().cast(), length + 2 * page) };
}

/// Whether a debugger is attached to this process.
pub fn is_debugged() -> Result<bool> {
    // From bsd/sys/proc_info.h in Apple's XNU, as `libc` lacks it.
    const PROC_FLAG_TRACED: u32 = 2;

    // SAFETY: this type is made of numbers, which can all be zero.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&info) as libc::c_int;
    // SAFETY: the pointer and the size are those of `info`, which is the type for this request.
    let written = unsafe {
        libc::proc_pidinfo(
            std::process::id() as libc::pid_t,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if written != size {
        return Err(io::Error::last_os_error().into());
    }
    Ok(info.pbi_flags & PROC_FLAG_TRACED != 0)
}

/// For a new process that is still a copy of the browser: keeps debuggers out until its program
/// starts. If one is there already, the system ends the process, and the browser sees a vault that
/// has ended. Only makes a system call, so it can run between fork and exec.
pub fn close_until_exec() -> io::Result<()> {
    // SAFETY: this request is about the process itself and ignores the other arguments.
    if unsafe { libc::ptrace(libc::PT_DENY_ATTACH, 0, null_mut(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// If a debugger is already attached, the system ends this process here. That request doesn't stop
/// `task_for_pid`, which only the Hardened Runtime does, so without that a release doesn't start.
pub fn protect_process() -> Result<()> {
    const UNSIGNED: &str = "the vault isn't signed with the Hardened Runtime";
    if !has_hardened_runtime()? {
        if !cfg!(debug_assertions) {
            return Err(Error::Refused(UNSIGNED));
        }
        eprintln!("Only allowed in a debug build: {UNSIGNED}");
    }
    close_until_exec()?;
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a whole `rlimit`, which is only read.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Also false if the signature has the entitlement that lets debuggers in again.
fn has_hardened_runtime() -> Result<bool> {
    // From bsd/sys/codesign.h and osfmk/kern/cs_blobs.h in Apple's XNU, as `libc` lacks them.
    const CS_OPS_STATUS: libc::c_uint = 0;
    const CS_GET_TASK_ALLOW: u32 = 0x0000_0004;
    const CS_RUNTIME: u32 = 0x0001_0000;
    unsafe extern "C" {
        fn csops(
            process: libc::pid_t,
            operation: libc::c_uint,
            data: *mut c_void,
            size: libc::size_t,
        ) -> libc::c_int;
    }

    let mut flags = 0_u32;
    // SAFETY: this operation writes one 32-bit number, and `flags` has room for it. Zero stands
    // for this process.
    let result = unsafe {
        csops(
            0,
            CS_OPS_STATUS,
            (&raw mut flags).cast(),
            size_of_val(&flags),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(flags & (CS_RUNTIME | CS_GET_TASK_ALLOW) == CS_RUNTIME)
}
