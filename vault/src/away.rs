//! Whether somebody can be at the computer. The session looks at this every second while the vault
//! is open, which needs neither a window nor a thread of its own.

use std::time::Duration;

/// How long the computer has slept since it was started. Zero if it doesn't say.
pub fn slept() -> Duration {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // One goes on during sleep, and the other one doesn't.
        #[cfg(target_os = "linux")]
        let (always, awake) = (libc::CLOCK_BOOTTIME, libc::CLOCK_MONOTONIC);
        #[cfg(target_os = "macos")]
        let (always, awake) = (libc::CLOCK_MONOTONIC_RAW, libc::CLOCK_UPTIME_RAW);
        let read = |clock| {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: only writes to `time`.
            unsafe { libc::clock_gettime(clock, &mut time) };
            Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
        };
        let awake = read(awake);
        read(always).saturating_sub(awake)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::WindowsProgramming::{
            QueryInterruptTime, QueryUnbiasedInterruptTime,
        };
        let (mut always, mut awake) = (0, 0);
        // SAFETY: both only write to the number that they get.
        unsafe {
            QueryUnbiasedInterruptTime(&mut awake);
            QueryInterruptTime(&mut always);
        }
        // In steps of 100 nanoseconds.
        Duration::from_micros(always.saturating_sub(awake) / 10)
    }
}

/// Whether the person has to sign in to the computer again. Linux doesn't say, at least not without
/// a connection to other services.
#[cfg(target_os = "linux")]
pub fn is_screen_locked() -> bool {
    false
}

#[cfg(target_os = "macos")]
pub fn is_screen_locked() -> bool {
    use std::ptr::NonNull;

    use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *mut CFDictionary<CFString, CFType>;
    }

    // SAFETY: takes nothing, and may be called at any time. The keys are always strings.
    let Some(session) = NonNull::new(unsafe { CGSessionCopyCurrentDictionary() }) else {
        return false;
    };
    // SAFETY: a function with "Copy" in its name hands over what it returns.
    let session = unsafe { CFRetained::from_raw(session) };
    // Apple doesn't document this one, but many programs depend on it. Only there while locked.
    let value = session.get(&CFString::from_static_str("CGSSessionScreenIsLocked"));
    value.is_some_and(|value| {
        (value.downcast_ref::<CFBoolean>()).is_some_and(CFBoolean::as_bool)
            || (value.downcast_ref::<CFNumber>())
                .is_some_and(|number| number.as_i64().is_some_and(|number| number != 0))
    })
}

#[cfg(windows)]
pub fn is_screen_locked() -> bool {
    use std::ptr::null_mut;

    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory,
        WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };

    let mut start = null_mut();
    let mut size = 0;
    // SAFETY: only writes to these two.
    let works = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut start,
            &mut size,
        )
    };
    if works == 0 || start.is_null() {
        return false;
    }
    let is_whole = size as usize >= size_of::<WTSINFOEXW>();
    // SAFETY: Windows has filled this many bytes, and all of its parts are numbers.
    let info = is_whole.then(|| unsafe { start.cast::<WTSINFOEXW>().read_unaligned() });
    // SAFETY: comes from the call above, and nothing uses it any more.
    unsafe { WTSFreeMemory(start.cast()) };
    info.is_some_and(|info| {
        // SAFETY: there is no other level, and any bytes are numbers.
        let level = unsafe { info.Data.WTSInfoExLevel1 };
        // Services run in session 0, where nobody can sign in.
        info.Level == 1
            && level.SessionId != 0
            && level.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
    })
}

/// Calls `act` right before the computer sleeps, which waits two seconds for it at most. What is in the
/// memory then can end up on the disk. Only Windows says it without a connection to other services
/// or an event loop.
#[cfg(windows)]
pub fn before_sleep<A: Fn() + Send + Sync + 'static>(act: A) {
    use std::ffi::c_void;
    use std::ptr::{from_mut, null_mut};

    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_APMSUSPEND};

    unsafe extern "system" fn called<A: Fn()>(
        act: *const c_void,
        event: u32,
        _: *const c_void,
    ) -> u32 {
        if event == PBT_APMSUSPEND {
            // SAFETY: this is the one from below, which is never freed.
            (unsafe { &*act.cast::<A>() })();
        }
        0
    }

    // Both stay until the program ends, as Windows can call at any time.
    let call = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(called::<A>),
        Context: from_mut(Box::leak(Box::new(act))).cast(),
    }));
    let mut registration = null_mut();
    // SAFETY: with this flag, the second one is a function and what it gets. If this fails, the
    // vault still notices the sleep afterwards.
    unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            from_mut(call).cast(),
            &mut registration,
        );
    }
}
