//! The vault program as people get it.
#![cfg(not(feature = "test-prompts"))]

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use rustybrowser_vault::launch;

const VAULT: &str = env!("CARGO_BIN_EXE_rustybrowser-vault");
const VARIABLE: &str = "RUSTYBROWSER_VAULT_CONNECTION";

/// Runs the vault to its end, which has to be a failure, and returns what it says about it.
fn complaint(command: &mut Command) -> String {
    let mut vault = command.stderr(Stdio::piped()).spawn().unwrap();
    let mut text = String::new();
    let mut output = vault.stderr.take().unwrap();
    output.read_to_string(&mut text).unwrap();
    assert!(!vault.wait().unwrap().success(), "{text}");
    text
}

#[test]
fn starting_it_by_hand_is_of_no_use() {
    let text = complaint(Command::new(VAULT).stdin(Stdio::null()));
    assert!(text.contains("only be started by the browser"), "{text}");
}

/// This test imitates the browser, but it isn't in the vault's folder.
#[test]
fn it_refuses_programs_in_other_folders() {
    let mut vault = launch::start(Path::new(VAULT)).unwrap();
    assert!(vault.connection.receive().unwrap().is_none());
    assert!(vault.child.wait(Duration::from_secs(60)).unwrap());

    // `launch` throws the reason away, so start it once more without.
    let mut command = Command::new(VAULT);
    let _connection = connect(&mut command);
    let text = complaint(&mut command);
    assert!(text.contains("wasn't started by the browser"), "{text}");
}

/// Gives the vault a connection as `launch` does. Returns this side, which has to stay open.
#[cfg(unix)]
fn connect(command: &mut Command) -> impl Sized + use<> {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (own, others) = UnixStream::pair().unwrap();
    command.env(VARIABLE, "stdin").stdin(OwnedFd::from(others));
    own
}

#[cfg(windows)]
fn connect(command: &mut Command) -> impl Sized + use<> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    let (input, own_output) = std::io::pipe().unwrap();
    let (own_input, output) = std::io::pipe().unwrap();
    let handles = [input.as_raw_handle(), output.as_raw_handle()];
    for handle in handles {
        // SAFETY: the handle is open.
        let result =
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        assert_ne!(result, 0);
    }
    let [input_number, output_number] = handles.map(|handle| handle as usize);
    command
        .env(VARIABLE, format!("{input_number},{output_number}"))
        .stdin(Stdio::null());
    (input, own_output, own_input, output)
}
