//! Linux and macOS: only the permissions of the file protect the device secret, for now.
//!
//! Linux could use the TPM through the `tpm2-tss` library, but it's often not installed, and most
//! distributions let only root and members of a special group use the chip. On macOS, keys in the
//! Secure Enclave can only be kept by apps that are signed with an Apple developer account.

use zeroize::Zeroizing;

use super::{Protection, exact_key};
use crate::secret::Key;
use crate::{Error, Result};

pub fn seal(key: &Key) -> Result<(Protection, Zeroizing<Vec<u8>>)> {
    Ok((Protection::FileOnly, Zeroizing::new(key.bytes().to_vec())))
}

pub fn unseal(protection: Protection, sealed: &[u8]) -> Result<Key> {
    match protection {
        Protection::FileOnly => exact_key(sealed),
        // The file comes from a Windows computer.
        Protection::ChipAlone | Protection::Account | Protection::Chip => Err(Error::WrongKey),
    }
}
