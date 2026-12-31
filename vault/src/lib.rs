//! Keeps passwords, passkeys and saved sign-ins, apart from the browser.
//!
//! The vault is its own program. The browser starts it, talks to it over a private connection,
//! and gets one item at a time, only after the person has unlocked it. See `docs/vault.md`.
//!
//! The browser uses this library without the feature `program`, and then has only what it needs to
//! start the vault and talk to it.

#[cfg(feature = "keys")]
pub mod crypto;
pub mod data_folder;
pub mod error;
#[cfg(feature = "keys")]
#[cfg_attr(not(feature = "program"), allow(unused))]
pub mod harden;
// Only `launch` and `secret` need some of it then. The rest could break the browser.
#[cfg(not(feature = "keys"))]
#[allow(unused)]
mod harden;
pub mod launch;
pub mod protocol;
#[cfg(feature = "keys")]
pub mod recovery;
pub mod secret;
#[cfg(feature = "keys")]
pub mod strength;

// The files are beside this one. They are in a module only so that one condition is enough.
#[cfg(feature = "program")]
#[path = "."]
mod program {
    pub mod away;
    pub mod backup;
    pub mod desk;
    pub mod device;
    pub mod files;
    pub mod model;
    pub mod passkeys;
    pub mod passwords;
    pub mod presence;
    pub mod session;
    pub mod setup;
    pub mod sign_ins;
    pub mod sites;
    pub mod store;
    pub mod transfer;
    pub mod window;
}

pub use error::{Error, Result};
#[cfg(feature = "program")]
pub use program::*;
