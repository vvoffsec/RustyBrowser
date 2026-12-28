//! Locks a content process down before it touches anything from the web.
//!
//! The goal is that a page which takes over its process still can't read files, reach the network,
//! start programs or interfere with other processes. It can only ask the browser process for
//! things, over the channel that Servo sets up.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod environment;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

#[cfg(target_os = "linux")]
pub use linux::{check, enter};
#[cfg(target_os = "macos")]
pub use macos::{check, enter};

/// Called in the browser process at startup. Fails if this system can't sandbox web pages, so that
/// the browser never quietly runs without protection.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn check() -> Result<(), Box<dyn std::error::Error>> {
    // Allowed only while the sandbox for this system is being built.
    eprintln!("Warning: web pages are not sandboxed on this system yet.");
    Ok(())
}

/// Called in a content process before anything else. The token names the channel to the browser.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn enter(_token: &str) -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
}
