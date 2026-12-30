//! Types for secrets. They are wiped when they're dropped, and never printed. What needs
//! cryptography, such as comparing them in constant time, is in `crypto.rs`: the browser uses
//! this file without that.

use std::fmt;
use std::hash::{Hash, Hasher};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::harden::SecretMemory;

pub const KEY_SIZE: usize = 32;

/// A 256-bit key, in memory that the system keeps apart from other processes and the swap file.
pub struct Key(SecretMemory);

impl Key {
    /// Wipes `bytes` after copying them.
    pub fn take(bytes: &mut [u8; KEY_SIZE]) -> Self {
        let key = Self::fill(|own| own.copy_from_slice(bytes));
        bytes.zeroize();
        key
    }

    /// Nothing if it isn't as long as a key.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        (bytes.len() == KEY_SIZE).then(|| Self::fill(|own| own.copy_from_slice(bytes)))
    }

    /// Lets `write` put the key straight into its protected place.
    pub fn fill(write: impl FnOnce(&mut [u8])) -> Self {
        let mut memory = SecretMemory::new(KEY_SIZE);
        write(&mut memory);
        Self(memory)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Key(..)")
    }
}

macro_rules! secret {
    ($(#[$doc:meta])* $name:ident, $inner:ty, $borrowed:ty) => {
        $(#[$doc])*
        #[derive(Clone, Default, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Zeroizing<$inner>);

        impl $name {
            pub fn new(value: $inner) -> Self {
                Self(Zeroizing::new(value))
            }

            /// Shows the secret. Don't keep copies of it.
            pub fn reveal(&self) -> &$borrowed {
                &self.0
            }
        }

        impl From<&$borrowed> for $name {
            fn from(value: &$borrowed) -> Self {
                Self::new(value.to_owned())
            }
        }

        /// For maps in memory. Those use a random key for this.
        impl Hash for $name {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.reveal().hash(state);
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    };
}

secret!(
    /// Text such as a password.
    SecretString,
    String,
    str
);
secret!(
    /// Bytes such as a decrypted item. A `Vec` that grows leaves copies behind, so reserve enough.
    SecretBytes,
    Vec<u8>,
    [u8]
);

/// Turns a value into bytes that are wiped after use. Nothing if they are more than `most`.
pub fn encode(value: &impl Serialize, most: usize) -> Option<Zeroizing<Vec<u8>>> {
    // The size comes first, because a buffer that grows leaves secrets behind.
    let size = postcard::experimental::serialized_size(value).ok()?;
    if size > most {
        return None;
    }
    let mut bytes = Zeroizing::new(vec![0; size]);
    postcard::to_slice(value, &mut bytes).ok()?;
    Some(bytes)
}

/// Reads what [`encode`] made. Nothing if it makes no sense, or if there is more after it.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    match postcard::take_from_bytes(bytes) {
        Ok((value, [])) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_back_whole_or_not_at_all() {
        let value = ("a password".to_owned(), 7_u64);
        let bytes = encode(&value, 12).unwrap();
        assert_eq!(bytes.len(), 12);
        assert!(encode(&value, 11).is_none());
        assert_eq!(decode(&bytes), Some(value));
        assert!(decode::<(String, u64)>(&bytes[..11]).is_none());
        assert!(decode::<(String, u64)>(&[&bytes[..], &[0]].concat()).is_none());
    }

    #[test]
    fn nothing_is_printed() {
        let text = format!(
            "{:?}{:?}{:?}",
            Key::fill(|own| own.fill(7)),
            SecretString::from("hunter2"),
            SecretBytes::from(&b"hunter2"[..])
        );
        assert_eq!(text, "Key(..)SecretString(..)SecretBytes(..)");
    }
}
