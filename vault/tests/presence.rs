//! Looks for Windows Hello and Touch ID with everything in place that the vault forbids itself. The
//! computers that run the tests have neither, so the answer has to be no, soon and without a prompt.
//! `presence::tests::by_hand` tries the rest, with a person.
#![cfg(any(windows, target_os = "macos"))]

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use rustybrowser_vault::harden::protect_process;
use rustybrowser_vault::presence;

#[test]
fn looking_never_waits_for_a_person() {
    protect_process().unwrap();
    #[cfg(windows)]
    windows_hello_may_load();

    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let found = presence::find().is_some();
        let offered = presence::can_set_up();
        // On a computer where this would show a prompt, the test must leave it out.
        let set_up = (!offered).then(|| presence::set_up("A test", 0).is_ok());
        done.send((found, offered, set_up)).unwrap();
    });
    let (found, offered, set_up) = result
        .recv_timeout(Duration::from_secs(20))
        .expect("there is an answer without a person");
    println!("found: {found}, offered: {offered}");
    if std::env::var_os("CI").is_some() {
        assert!(!found && !offered);
    }
    assert!(set_up.is_none_or(|set_up| set_up == found));
}

/// `presence::find` can't tell whether Windows Hello is missing or `protect_process` has shut its
/// library out, so this asks for the reason.
#[cfg(windows)]
fn windows_hello_may_load() {
    use windows_sys::Win32::Foundation::{ERROR_DYNAMIC_CODE_BLOCKED, ERROR_INVALID_IMAGE_HASH};
    use windows_sys::Win32::Security::Cryptography::{
        MS_NGC_KEY_STORAGE_PROVIDER, NCryptFreeObject, NCryptOpenStorageProvider,
    };

    let mut provider = 0;
    // SAFETY: the name is a constant that ends with a zero, and the handle is closed only if there
    // is one.
    let status = unsafe {
        let status = NCryptOpenStorageProvider(&mut provider, MS_NGC_KEY_STORAGE_PROVIDER, 0);
        if status == 0 {
            NCryptFreeObject(provider);
        }
        status as u32
    };
    println!("the provider of Windows Hello: {status:#x}");
    for blocked in [ERROR_INVALID_IMAGE_HASH, ERROR_DYNAMIC_CODE_BLOCKED] {
        assert!(status != blocked && status != 0x8007_0000 | blocked);
    }
}
