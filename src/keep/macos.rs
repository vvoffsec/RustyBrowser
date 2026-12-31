//! The key is in the person's keychain, which their password opens when they sign in.
//!
//! The system's own program for that writes and reads it. The keychain lets a program read what it
//! wrote itself, but would ask the person again for each new version of a browser that Apple hasn't
//! signed.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use zeroize::Zeroizing;

use super::{KEY_LENGTH, Key, new_key};

const PROGRAM: &str = "/usr/bin/security";
const NAME: &str = "RustyBrowser history and bookmarks";
/// What the program ends with if there is no such key.
const NOT_FOUND: i32 = 44;

pub fn key(_: &Path) -> Result<Key, String> {
    let output = Command::new(PROGRAM)
        .args([
            "find-generic-password",
            "-a",
            "RustyBrowser",
            "-s",
            NAME,
            "-w",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        let text = Zeroizing::new(output.stdout);
        return from_hex(text.trim_ascii()).ok_or("the key is damaged".into());
    }
    if output.status.code() != Some(NOT_FOUND) {
        return Err(reason(&output));
    }
    if !has_keychain() {
        return Err("there is no keychain".into());
    }
    let key = new_key()?;
    // Not as an argument, because every program can see those.
    let hex: Zeroizing<String> = Zeroizing::new(key.iter().map(|it| format!("{it:02x}")).collect());
    let order = Zeroizing::new(format!(
        "add-generic-password -a RustyBrowser -s \"{NAME}\" -w {}\n",
        *hex
    ));
    let mut program = Command::new(PROGRAM)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut input = program.stdin.take().expect("it has an input");
    let written = input.write_all(order.as_bytes());
    drop(input);
    let output = program
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    written.map_err(|error| error.to_string())?;
    // It says nothing if that worked.
    if output.status.success() && output.stderr.is_empty() {
        Ok(key)
    } else {
        Err(reason(&output))
    }
}

/// Without one, writing the key would bring up a question of the system and wait for the answer.
fn has_keychain() -> bool {
    let output = Command::new(PROGRAM)
        .arg("default-keychain")
        .stdin(Stdio::null())
        .output();
    // It names one even if its file is gone, in quotes.
    output.is_ok_and(|output| {
        let text = String::from_utf8_lossy(&output.stdout);
        output.status.success() && Path::new(text.trim().trim_matches('"')).exists()
    })
}

fn reason(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    format!("the keychain says: {}", text.trim())
}

fn from_hex(text: &[u8]) -> Option<Key> {
    let text = std::str::from_utf8(text).ok()?;
    let mut key = Key::default();
    if text.len() != 2 * KEY_LENGTH {
        return None;
    }
    for (place, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * place..2 * place + 2)?, 16).ok()?;
    }
    Some(key)
}
