//! macOS can end a program without closing its windows first: with Cmd+Q, from the menu and the Dock,
//! and when the person signs out. winit only hears of it when it's too late to ask.

use std::sync::atomic::{AtomicBool, Ordering};

use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, ffi, sel};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};

static LOSES_FILES: AtomicBool = AtomicBool::new(false);
static IS_WANTED: AtomicBool = AtomicBool::new(false);

type MayEnd = extern "C-unwind" fn(&AnyObject, Sel, &AnyObject) -> NSApplicationTerminateReply;

/// It may come while the browser does something else, so it only looks at these two.
extern "C-unwind" fn may_end(_: &AnyObject, _: Sel, _: &AnyObject) -> NSApplicationTerminateReply {
    if LOSES_FILES.load(Ordering::Relaxed) {
        IS_WANTED.store(true, Ordering::Relaxed);
        NSApplicationTerminateReply::TerminateCancel
    } else {
        NSApplicationTerminateReply::TerminateNow
    }
}

/// From now on, the system asks whether the browser may end. winit doesn't let others hear that.
pub fn listen() {
    let app = MainThreadMarker::new().map(NSApplication::sharedApplication);
    let Some((app, delegate)) = app.and_then(|app| app.delegate().map(|it| (app, it))) else {
        return;
    };
    let listener: &AnyObject = (*delegate).as_ref();
    let class = std::ptr::from_ref(listener.class()).cast_mut();
    // SAFETY: the function returns a number and takes its object, its name and the program. That's what
    // the types say, and what the system expects. Classes may get methods at any time.
    let was_added = unsafe {
        let may_end = std::mem::transmute::<MayEnd, Imp>(may_end);
        ffi::class_addMethod(
            class,
            sel!(applicationShouldTerminate:),
            may_end,
            c"Q@:@".as_ptr(),
        )
    };
    debug_assert!(was_added.as_bool());
    // The system may have looked already at what it can ask.
    app.setDelegate(None);
    app.setDelegate(Some(&delegate));
}

/// Whether the person wanted to end the browser and has to be asked first. From now on, that's so if
/// it `loses_files`.
pub fn is_wanted(loses_files: bool) -> bool {
    LOSES_FILES.store(loses_files, Ordering::Relaxed);
    IS_WANTED.swap(false, Ordering::Relaxed)
}
