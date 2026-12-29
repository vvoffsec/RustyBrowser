//! Keeps other programs of the same person out of this process and its memory.
//!
//! What stays open: whoever starts the process decides what it loads. Administrators can read
//! everything. Only `SecretMemory` is kept out of the swap file; ordinary memory isn't, and the
//! file for hibernating contains both.
//!
//! A program that opens the process before `protect_process` has run can keep that access. On
//! Windows, `launch` therefore closes the vault before it runs. On Linux the installer has to, and
//! on macOS the signature does: see `docs/vault.md`. A debugger that is there already is noticed on
//! Linux and macOS, unless it hides that.

use std::alloc::{Layout, handle_alloc_error};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};

use zeroize::Zeroize;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod system;
#[cfg(windows)]
#[path = "windows.rs"]
mod system;
#[cfg(unix)]
mod unix;

#[cfg(windows)]
pub(crate) use system::{AccessAtStart, close_later_threads, person};
#[cfg(unix)]
pub(crate) use system::{close_until_exec, is_debugged};

/// Stays true once it is: what has been in the swap file may still be on the disk later.
static MAY_BE_SWAPPED: AtomicBool = AtomicBool::new(false);

/// Memory for a small secret, wiped when dropped. It has its own pages, with a page on each side
/// that nobody can touch, so that a read or write past the end of something else can't reach it.
///
/// The pages are locked, which keeps them out of the swap file. Systems limit how much a program
/// may lock. Past that limit the memory still works and has every other protection, but the system
/// may swap it out: a vault that stops working with many items would be worse. The person can be
/// told: see [`keys_may_be_swapped`].
pub struct SecretMemory {
    /// The whole mapping, including the guard pages.
    mapping: NonNull<u8>,
    /// Bytes between the guard pages.
    length: usize,
    size: usize,
}

// SAFETY: it owns its mapping, which any thread may use, and lends it out by the usual rules.
unsafe impl Send for SecretMemory {}
// SAFETY: as above; a shared `SecretMemory` can only be read.
unsafe impl Sync for SecretMemory {}

impl SecretMemory {
    /// Filled with zeros. Ends the program if there is no memory left, as `Vec` does.
    pub fn new(size: usize) -> Self {
        let page = system::page_size();
        let length = size.max(1).checked_next_multiple_of(page);
        let mapping = length
            .filter(|length| *length <= isize::MAX as usize - 2 * page)
            .and_then(|length| Some((system::map(length, page)?, length)));
        let Some((mapping, length)) = mapping else {
            handle_alloc_error(Layout::new::<Self>());
        };
        Self {
            mapping,
            length,
            size,
        }
    }

    /// The secret ends where the second guard page starts, so that even one byte too far is caught.
    fn start(&self) -> *mut u8 {
        let offset = system::page_size() + self.length - self.size;
        // SAFETY: the mapping is a page, `length` bytes and a page, and `size` is at most `length`.
        unsafe { self.mapping.as_ptr().add(offset) }
    }
}

impl Deref for SecretMemory {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: these bytes are readable, were set to zero by the system, and live as long as
        // `self`, which is borrowed.
        unsafe { slice::from_raw_parts(self.start(), self.size) }
    }
}

impl DerefMut for SecretMemory {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`; the bytes are writable and `self` is borrowed exclusively.
        unsafe { slice::from_raw_parts_mut(self.start(), self.size) }
    }
}

impl Drop for SecretMemory {
    fn drop(&mut self) {
        self.zeroize();
        // SAFETY: `map` returned this mapping for this length, and nothing uses it after this.
        unsafe { system::unmap(self.mapping, self.length, system::page_size()) };
    }
}

/// Whether a key was ever in memory that the system may write to the swap file, because it didn't
/// let the vault lock more. The vault's window should then tell the person, who can encrypt the
/// disk or raise the limit. Other programs of the person can lower that limit on Linux.
pub fn keys_may_be_swapped() -> bool {
    MAY_BE_SWAPPED.load(Ordering::Relaxed)
}

/// Locks memory, or remembers that it couldn't.
///
/// # Safety
/// These are whole pages that belong to the caller.
#[cfg(unix)]
unsafe fn lock(start: *mut libc::c_void, length: usize) {
    // SAFETY: the caller promises that these pages exist. Locking doesn't change them.
    let try_it = || unsafe { libc::mlock(start, length) == 0 };
    if !try_it() && !(raise_limit() && try_it()) {
        MAY_BE_SWAPPED.store(true, Ordering::Relaxed);
    }
}

/// Lets this process lock as much as it may allow itself.
#[cfg(unix)]
fn raise_limit() -> bool {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both pointers are to a whole `rlimit`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) != 0 {
            return false;
        }
        limit.rlim_cur = limit.rlim_max;
        libc::setrlimit(libc::RLIMIT_MEMLOCK, &limit) == 0
    }
}

/// Closes this process to others. Runs before anything else in the vault, and fails if a
/// protection that this system should have can't be turned on. Call it once.
pub fn protect_process() -> crate::Result<()> {
    system::protect_process()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_empty_and_keeps_what_is_written() {
        for size in [0, 1, 32, 4095, 4096, 4097, 100_000] {
            let mut memory = SecretMemory::new(size);
            assert_eq!(memory.len(), size);
            assert!(memory.iter().all(|byte| *byte == 0));
            memory.fill(7);
            assert!(memory.iter().all(|byte| *byte == 7));
        }
    }

    #[test]
    fn ends_at_the_guard_page() {
        for size in [1, 32, 33, 5000] {
            let memory = SecretMemory::new(size);
            let end = memory.as_ptr() as usize + size;
            assert!(end.is_multiple_of(system::page_size()));
        }
    }

    #[test]
    fn works_past_the_limit_for_locked_memory() {
        // 24 MB of pages. Linux often allows 8 MB, and Windows 200 KB until it's asked for more.
        let mut keys: Vec<_> = (0..6000).map(|_| SecretMemory::new(32)).collect();
        for (number, key) in keys.iter_mut().enumerate() {
            key.fill(number as u8);
        }
        for (number, key) in keys.iter().enumerate() {
            assert!(key.iter().all(|byte| *byte == number as u8));
        }
    }

    #[test]
    fn moves_between_threads() {
        let mut memory = SecretMemory::new(32);
        memory.fill(7);
        let memory = std::thread::spawn(move || memory).join().unwrap();
        assert_eq!(*memory, [7; 32]);
    }
}
