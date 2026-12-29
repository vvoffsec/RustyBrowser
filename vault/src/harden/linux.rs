//! Linux. Reading `/proc/<pid>/mem`, `process_vm_readv` and debuggers all ask the kernel the same
//! question, and for a process that isn't "dumpable" the answer is no.

use std::io;
use std::ptr::{NonNull, null_mut};

use crate::{Error, Result};

pub fn page_size() -> usize {
    // SAFETY: only asks for a number.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// Maps `length` zeroed bytes between two guard pages, and returns the start of the first guard.
///
/// `memfd_secret` isn't used. It would remove the pages from the kernel's own view, but then the
/// computer can't hibernate for as long as the vault runs. Without it, an administrator can read
/// them more easily, but has other ways in any case, such as changing the running vault. And an
/// image of the memory that is written to the disk to hibernate contains them, locked or not:
/// only an encrypted disk protects that.
pub fn map(length: usize, page: usize) -> Option<NonNull<u8>> {
    let whole = length + 2 * page;
    // SAFETY: asks for a new mapping, away from all existing ones.
    let mapping = unsafe {
        libc::mmap(
            null_mut(),
            whole,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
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
        // Fails past the limit; see `SecretMemory`.
        libc::mlock(middle, length);
        // Not in crash dumps, and not in child processes. If the kernel lacks one of these, the
        // protection of the process still stands.
        libc::madvise(middle, length, libc::MADV_DONTDUMP);
        libc::madvise(middle, length, libc::MADV_DONTFORK);
    }
    NonNull::new(mapping.cast())
}

/// # Safety
/// `mapping` comes from `map` with the same `length` and `page`, and isn't used afterwards.
pub unsafe fn unmap(mapping: NonNull<u8>, length: usize, page: usize) {
    // SAFETY: the caller promises that this is a whole mapping that nothing uses.
    unsafe { libc::munmap(mapping.as_ptr().cast(), length + 2 * page) };
}

/// Children inherit the ban on new rights: `sudo` and other setuid programs don't work below this
/// process. The rest ends when a child starts another program.
///
/// Most entries of this process in `/proc` now belong to root. Other programs of the person can't
/// look up which program this is there, and this process can't open some of its own.
///
/// A program that opened `/proc/<pid>/mem` before this keeps its access. The kernel closes a
/// process from its very start if the person may run its file but not read it, which is up to the
/// installer: see `docs/vault.md`. The vault can't make up for that by starting itself again. The
/// new process would be open at first too, and if the file for it were made unreadable, whoever
/// got into the first process could still change what it starts.
///
/// Known gap: Snap packages. Programs in a Snap may depend on the entries in `/proc` that this
/// closes, and on gaining rights through helpers. We don't make Snaps, and this isn't tested there.
pub fn protect_process() -> Result<()> {
    // This also stops crash dumps, even those that go to a program instead of a file, which don't
    // care about the limit below.
    set(libc::PR_SET_DUMPABLE, 0)?;
    set(libc::PR_SET_NO_NEW_PRIVS, 1)?;
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a whole `rlimit`, which is only read.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } != 0 {
        return Err(io::Error::last_os_error().into());
    }

    if get(libc::PR_GET_DUMPABLE) != 0 || get(libc::PR_GET_NO_NEW_PRIVS) != 1 {
        return Err(Error::Unsupported("closing the process to others"));
    }
    Ok(())
}

fn set(option: libc::c_int, value: libc::c_ulong) -> Result<()> {
    let unused: libc::c_ulong = 0;
    // SAFETY: both options used here take a number and no pointers.
    if unsafe { libc::prctl(option, value, unused, unused, unused) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn get(option: libc::c_int) -> libc::c_int {
    let unused: libc::c_ulong = 0;
    // SAFETY: both options used here take no arguments and return a number.
    unsafe { libc::prctl(option, unused, unused, unused, unused) }
}

#[cfg(test)]
mod tests {
    use crate::harden::SecretMemory;

    /// The kernel's flags for the mapping that holds `address`, from `/proc/self/smaps`.
    fn flags_of(address: usize) -> String {
        let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut inside = false;
        for line in maps.lines() {
            let range = line.split(' ').next().unwrap().split_once('-');
            if let Some((start, end)) = range
                && let Ok(start) = usize::from_str_radix(start, 16)
                && let Ok(end) = usize::from_str_radix(end, 16)
            {
                inside = (start..end).contains(&address);
            } else if inside && let Some(flags) = line.strip_prefix("VmFlags:") {
                return format!("{flags} ");
            }
        }
        panic!("no such mapping");
    }

    #[test]
    fn stays_out_of_dumps_and_children() {
        let memory = SecretMemory::new(32);
        let flags = flags_of(memory.as_ptr() as usize);
        // "Don't dump" and "don't copy".
        assert!(flags.contains(" dd ") && flags.contains(" dc "), "{flags}");
    }

    #[test]
    fn has_guards_on_both_sides() {
        let memory = SecretMemory::new(32);
        let end = memory.as_ptr() as usize + 32;
        for guard in [end, end - super::page_size() - 1] {
            let flags = flags_of(guard);
            assert!(
                !flags.contains(" rd ") && !flags.contains(" wr "),
                "{flags}"
            );
        }
    }
}
