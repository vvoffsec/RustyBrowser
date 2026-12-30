//! Keeps passwords, passkeys and saved sign-ins, apart from the browser.
//!
//! The vault is its own program. The browser starts it, talks to it over a private connection,
//! and gets one item at a time, only after the person has unlocked it. See `docs/vault.md`.
//!
//! The browser uses this library without the feature `program`, and then has only what it needs to
//! start the vault and talk to it.

pub mod error;
#[cfg(feature = "program")]
pub mod harden;
// Only `launch` and `secret` need some of it then. The rest could break the browser.
#[cfg(not(feature = "program"))]
#[allow(unused)]
mod harden;
pub mod launch;
pub mod protocol;
pub mod secret;

// The files are beside this one. They are in a module only so that one condition is enough.
#[cfg(feature = "program")]
#[path = "."]
mod program {
    pub mod away;
    pub mod backup;
    pub mod crypto;
    pub mod desk;
    pub mod device;
    pub mod files;
    pub mod model;
    pub mod passkeys;
    pub mod presence;
    pub mod recovery;
    pub mod session;
    pub mod setup;
    pub mod sign_ins;
    pub mod sites;
    pub mod store;
    pub mod strength;
    pub mod transfer;
    pub mod window;
}

pub use error::{Error, Result};
#[cfg(feature = "program")]
pub use program::*;
