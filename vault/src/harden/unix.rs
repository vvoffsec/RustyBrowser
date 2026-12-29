//! Memory for secrets on Linux and macOS.

use std::ptr::{NonNull, null_mut};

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
        super::system::advise(middle, length);
    }
    NonNull::new(mapping.cast())
}

/// # Safety
/// `mapping` comes from `map` with the same `length` and `page`, and isn't used afterwards.
pub unsafe fn unmap(mapping: NonNull<u8>, length: usize, page: usize) {
    // SAFETY: the caller promises that this is a whole mapping that nothing uses.
    unsafe { libc::munmap(mapping.as_ptr().cast(), length + 2 * page) };
}
