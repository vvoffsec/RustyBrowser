//! Locks a content process down before it touches anything from the web.
//!
//! The goal is that a page which takes over its process still can't read files, reach the network,
//! start programs or interfere with other processes. It can only ask the browser process for
//! things, over the channel that Servo sets up.
//!
//! Each system's module has the same two functions:
//!
//! - `check` runs in the browser process at startup, before anything else. It fails if this system
//!   can't sandbox web pages, so that the browser never quietly runs without protection.
//! - `enter` runs in a content process before anything else. Its token names the channel to the
//!   browser.

/// This variable is there if the system hasn't been asked for less motion. The changed copy of
/// `servo-layout` reads it in content processes.
pub const MOTION: &str = "RUSTYBROWSER_MOTION";

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod environment;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{check, clean_environment, enter};
#[cfg(target_os = "macos")]
pub use macos::{check, clean_environment, enter};
#[cfg(windows)]
pub use windows::{check, enter, load_only_trusted_libraries};
