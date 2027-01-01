/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Windows lets a thread that waits for a message or a time sleep until a tick of its clock, up to
//! 16 ms too long.

#![expect(unsafe_code)]

use std::cell::OnceCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE,
    RegisterWaitForSingleObject, SetWaitableTimerEx, TIMER_ALL_ACCESS, UnregisterWaitEx,
    WT_EXECUTEINWAITTHREAD,
};

/// Belongs to the thread that uses it first. It isn't a thread local, as those are dropped while
/// Windows lets no other thread start or end, and `drop` waits for one.
#[derive(Default)]
pub(crate) struct ExactTimer(OnceCell<Option<Timer>>);

impl ExactTimer {
    /// Unparks this thread at `deadline`, unless it asks for another time before that. Without a
    /// timer, the thread only has the deadline that it waits with.
    pub(crate) fn unpark_at(&self, deadline: Instant) {
        if let Some(timer) = self.0.get_or_init(Timer::new) {
            timer.set(deadline.saturating_duration_since(Instant::now()));
        }
    }
}

struct Timer {
    timer: HANDLE,
    wait: HANDLE,
    /// From a box, for `wait`.
    thread: *mut Thread,
}

impl Timer {
    fn new() -> Option<Self> {
        let mut wait = null_mut();
        // SAFETY: `drop` ends the wait before the thread's handle goes away.
        unsafe {
            let flags = CREATE_WAITABLE_TIMER_HIGH_RESOLUTION;
            let timer = CreateWaitableTimerExW(null(), null(), flags, TIMER_ALL_ACCESS);
            if timer.is_null() {
                return None;
            }
            let thread = Box::into_raw(Box::new(thread::current()));
            let context = thread.cast();
            let flags = WT_EXECUTEINWAITTHREAD;
            if RegisterWaitForSingleObject(&mut wait, timer, Some(unpark), context, INFINITE, flags) ==
                0
            {
                drop(Box::from_raw(thread));
                CloseHandle(timer);
                return None;
            }
            Some(Self {
                timer,
                wait,
                thread,
            })
        }
    }

    fn set(&self, duration: Duration) {
        // In steps of 100 ns, and negative because it starts now.
        let due = -i64::try_from(duration.as_nanos() / 100 + 1).unwrap_or(i64::MAX);
        // SAFETY: the timer is there until `drop`.
        unsafe { SetWaitableTimerEx(self.timer, &due, 0, None, null(), null(), 0) };
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: nobody uses them afterwards, and the first call waits for a running `unpark`.
        unsafe {
            UnregisterWaitEx(self.wait, INVALID_HANDLE_VALUE);
            CloseHandle(self.timer);
            drop(Box::from_raw(self.thread));
        }
    }
}

unsafe extern "system" fn unpark(thread: *mut c_void, _: bool) {
    // SAFETY: this is the address from `Timer::new`.
    unsafe { &*thread.cast::<Thread>() }.unpark();
}
