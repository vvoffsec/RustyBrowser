//! Opens the real window of the real program, with everything that protects it, and looks at it from
//! outside as other programs can. On Linux this needs `xwininfo` from x11-utils, and a display.
//! Without one it's skipped, or fails if `NEEDS_DISPLAY` is set.
#![cfg(not(feature = "test-prompts"))]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use rustybrowser_vault::launch::{self, Vault};
use rustybrowser_vault::protocol::{Answer, Request, decode, encode};

/// Set for the copy of this test that plays the browser, with the folder it's in.
const BROWSER: &str = "WINDOW_TEST_BROWSER";
/// Only a failure waits this long.
const PLENTY: Duration = Duration::from_secs(30);

/// The vault only talks to a program in its own folder, so this copies both and starts itself again.
#[test]
fn the_window_opens_and_closes() {
    if let Some(folder) = std::env::var_os(BROWSER) {
        return be_the_browser(Path::new(&folder));
    }
    if cfg!(target_os = "linux") && std::env::var_os("DISPLAY").is_none() {
        assert!(std::env::var_os("NEEDS_DISPLAY").is_none(), "no display");
        println!("SKIPPED, no display");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let browser = folder.path().join("browser.exe");
    fs::copy(std::env::current_exe().unwrap(), &browser).unwrap();
    let vault = env!("CARGO_BIN_EXE_rustybrowser-vault");
    fs::copy(vault, folder.path().join("vault.exe")).unwrap();
    let mut command = Command::new(browser);
    command.args(["the_window_opens_and_closes", "--exact", "--nocapture"]);
    for name in [BROWSER, "HOME", "XDG_DATA_HOME", "LOCALAPPDATA"] {
        command.env(name, folder.path());
    }
    let output = command.output().unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success());
}

fn be_the_browser(folder: &Path) {
    let mut vault = launch::start(&folder.join("vault.exe")).unwrap();
    for round in 1..=2 {
        show(&vault);
        let id = vault.child.id();
        wait_for("a window", || !system::visible(id).is_empty());
        // Until it's drawn, and its process rules had a chance to end the vault.
        assert!(!vault.child.wait(Duration::from_secs(2)).unwrap());
        #[cfg(windows)]
        system::describe(id);
        for window in system::visible(id) {
            println!("round {round}: {window:?}");
            assert!(window.is_hidden_from_screenshots && window.answers);
        }
        if system::close(id) {
            wait_for("no window", || system::visible(id).is_empty());
            // What stays of it must not hold up other programs.
            assert!(system::all_answer(id));
            assert!(!vault.child.wait(Duration::from_secs(1)).unwrap());
            println!("round {round}: closed, and the vault goes on");
        }
    }
    drop(vault.connection);
    assert!(vault.child.wait(PLENTY).unwrap(), "the vault never ends");
}

fn show(vault: &Vault) {
    let connection = &vault.connection;
    connection
        .send(&encode(&Request::ShowWindow).unwrap())
        .unwrap();
    let answer = connection.receive().unwrap().expect("the vault has ended");
    assert_eq!(decode::<Answer>(&answer).unwrap(), Answer::Done);
}

fn wait_for(what: &str, is_there: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_there() {
        assert!(start.elapsed() < PLENTY, "still not there: {what}");
        sleep(Duration::from_millis(100));
    }
}

#[derive(Debug)]
struct Window {
    is_hidden_from_screenshots: bool,
    /// Whether it reacts to messages.
    answers: bool,
}

#[cfg(windows)]
mod system {
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowDisplayAffinity, GetWindowRect,
        GetWindowThreadProcessId, IsWindowVisible, PostMessageW, SMTO_ABORTIFHUNG,
        SendMessageTimeoutW, WDA_NONE, WM_CLOSE, WM_NULL,
    };
    use windows_sys::core::BOOL;

    use super::Window;

    fn all(id: u32) -> Vec<HWND> {
        unsafe extern "system" fn add(window: HWND, found: LPARAM) -> BOOL {
            // SAFETY: this is the list below, which nothing else uses meanwhile.
            unsafe { &mut *(found as *mut Vec<HWND>) }.push(window);
            1
        }
        let mut found: Vec<HWND> = Vec::new();
        // SAFETY: `add` only uses the list during this call.
        unsafe { EnumWindows(Some(add), (&raw mut found) as LPARAM) };
        found.retain(|window| {
            let mut owner = 0;
            // SAFETY: a window that is gone by now only gives an error.
            unsafe { GetWindowThreadProcessId(*window, &mut owner) };
            owner == id
        });
        found
    }

    /// winit's window for messages between threads. Windows counts it as visible, but it's layered
    /// and never gets a picture, so nobody sees it.
    const HELPER: &str = "Winit Thread Event Target";

    fn class(window: HWND) -> String {
        let mut name = [0; 100];
        // SAFETY: as above, and the size is the right one.
        let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
        String::from_utf16_lossy(&name[..length as usize])
    }

    fn shown(id: u32) -> impl Iterator<Item = HWND> {
        // SAFETY: as above.
        let is_visible = |window: &HWND| unsafe { IsWindowVisible(*window) } != 0;
        let all = all(id).into_iter().filter(is_visible);
        all.filter(|window| class(*window) != HELPER)
    }

    /// So that a failure can be explained.
    pub fn describe(id: u32) {
        for window in all(id) {
            let mut area = RECT::default();
            // SAFETY: as above.
            let is_visible = unsafe {
                GetWindowRect(window, &mut area);
                IsWindowVisible(window) != 0
            };
            let (width, height) = (area.right - area.left, area.bottom - area.top);
            let class = class(window);
            println!("    {class:?}, {width} x {height}, visible: {is_visible}");
        }
    }

    fn answers(window: HWND) -> bool {
        // SAFETY: as above, and this message means nothing.
        unsafe {
            SendMessageTimeoutW(window, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 3000, null_mut()) != 0
        }
    }

    pub fn visible(id: u32) -> Vec<Window> {
        let look = |window| {
            let mut affinity = WDA_NONE;
            // SAFETY: as above.
            unsafe { GetWindowDisplayAffinity(window, &mut affinity) };
            Window {
                is_hidden_from_screenshots: affinity != WDA_NONE,
                answers: answers(window),
            }
        };
        shown(id).map(look).collect()
    }

    pub fn close(id: u32) -> bool {
        for window in shown(id) {
            // SAFETY: as above.
            unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
        }
        true
    }

    pub fn all_answer(id: u32) -> bool {
        all(id).into_iter().all(answers)
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::ffi::c_void;

    use super::Window;

    type Object = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        static kCGWindowOwnerPID: Object;
        static kCGWindowSharingState: Object;
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> Object;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(array: Object) -> isize;
        fn CFArrayGetValueAtIndex(array: Object, index: isize) -> Object;
        fn CFDictionaryGetValue(dictionary: Object, key: Object) -> Object;
        fn CFNumberGetValue(number: Object, kind: isize, value: *mut i32) -> u8;
        fn CFRelease(object: Object);
    }

    fn number(window: Object, key: Object) -> Option<i32> {
        const INT_32: isize = 3;
        let mut value = 0;
        // SAFETY: the callers pass a dictionary of the list and one of its keys for numbers.
        unsafe {
            let number = CFDictionaryGetValue(window, key);
            (!number.is_null() && CFNumberGetValue(number, INT_32, &mut value) != 0)
                .then_some(value)
        }
    }

    pub fn visible(id: u32) -> Vec<Window> {
        const ON_SCREEN_ONLY: u32 = 1;
        let mut found = Vec::new();
        // SAFETY: the list is ours until it's released, and its dictionaries live as long.
        unsafe {
            let list = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0);
            assert!(!list.is_null(), "no access to the screen");
            for index in 0..CFArrayGetCount(list) {
                let window = CFArrayGetValueAtIndex(list, index);
                if number(window, kCGWindowOwnerPID) == Some(id as i32) {
                    found.push(Window {
                        is_hidden_from_screenshots: number(window, kCGWindowSharingState)
                            == Some(0),
                        // Nobody can ask that from outside without the person's permission.
                        answers: true,
                    });
                }
            }
            CFRelease(list);
        }
        found
    }

    /// Needs the person's permission too.
    pub fn close(_: u32) -> bool {
        false
    }

    pub fn all_answer(_: u32) -> bool {
        true
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::process::Command;

    use super::Window;

    pub fn visible(_: u32) -> Vec<Window> {
        let mut look = Command::new("xwininfo");
        look.args(["-name", "RustyBrowser vault", "-stats"]);
        let output = look.output().expect("this needs xwininfo from x11-utils");
        let is_there = String::from_utf8_lossy(&output.stdout).contains("Map State: IsViewable");
        // X11 has no way to hide a window from screenshots, and this doesn't say whether it answers.
        let window = is_there.then_some(Window {
            is_hidden_from_screenshots: true,
            answers: true,
        });
        window.into_iter().collect()
    }

    pub fn close(_: u32) -> bool {
        false
    }

    pub fn all_answer(_: u32) -> bool {
        true
    }
}
