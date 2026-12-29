//! Keeps passwords, passkeys and saved sign-ins, apart from the browser.
//!
//! The vault is its own program. The browser starts it, talks to it over a private connection,
//! and gets one item at a time, only after the person has unlocked it. See `docs/vault.md`.

pub mod away;
pub mod backup;
pub mod crypto;
pub mod desk;
pub mod device;
pub mod error;
pub mod files;
pub mod harden;
pub mod launch;
pub mod model;
pub mod passkeys;
pub mod presence;
pub mod protocol;
pub mod recovery;
pub mod secret;
pub mod session;
pub mod setup;
pub mod sign_ins;
pub mod sites;
pub mod store;
pub mod strength;
pub mod transfer;
pub mod window;

pub use error::{Error, Result};
