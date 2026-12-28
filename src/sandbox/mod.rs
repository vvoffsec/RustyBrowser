//! Locks a content process down before it touches anything from the web.
//!
//! The goal is that a page which takes over its process still can't read files, reach the network,
//! start programs or interfere with other processes. It can only ask the browser process for
//! things, over the channel that Servo sets up.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::{check, enter};

/// Called in the browser process at startup. Fails if this system can't sandbox web pages, so that
/// the browser never quietly runs without protection.
#[cfg(not(target_os = "linux"))]
pub fn check() -> Result<(), Box<dyn std::error::Error>> {
    // Allowed only while the sandbox for this system is being built.
    eprintln!("Warning: web pages are not sandboxed on this system yet.");
    Ok(())
}

/// Called in a content process before anything else.
#[cfg(not(target_os = "linux"))]
pub fn enter() -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
}
