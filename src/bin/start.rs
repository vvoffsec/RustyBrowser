//! Starts the newest version of the browser on this computer. This is the program that people open.
//! It never changes, so an update can't break it, and it goes back to an older version if a new one
//! doesn't start.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io;

#[path = "../versions.rs"]
#[allow(dead_code)]
mod versions;

fn main() -> io::Result<()> {
    versions::start_newest();
    // The one that came with this program.
    Err(versions::start(
        &std::env::current_exe()?.with_file_name("files"),
    ))
}
