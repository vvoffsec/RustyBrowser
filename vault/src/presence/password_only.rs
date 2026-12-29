//! Linux has nothing that brings back a key only for the person: the common service for
//! fingerprints answers yes or no, which a patched program can fake.

use super::Method;
use crate::secret::Key;
use crate::{Error, Result};

const UNSUPPORTED: Error = Error::Unsupported("Windows Hello and Touch ID");

#[derive(Default)]
pub struct Sealed(());

pub fn find() -> Option<Method> {
    None
}

pub fn can_set_up() -> bool {
    false
}

pub fn set_up(_reason: &str, _window: isize) -> Result<Method> {
    Err(UNSUPPORTED)
}

pub fn seal(_key: &Key) -> Result<Sealed> {
    Err(UNSUPPORTED)
}

pub fn open(_sealed: &Sealed, _reason: &str, _window: isize) -> Result<Key> {
    Err(UNSUPPORTED)
}
