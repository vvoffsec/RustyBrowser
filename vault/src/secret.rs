//! Types for secrets. They are wiped when they're dropped, never printed, and compared in
//! constant time.

use std::fmt;
use std::hash::{Hash, Hasher};

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::hkdf;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::harden::SecretMemory;

pub const KEY_SIZE: usize = 32;

/// A 256-bit key, in memory that the system keeps apart from other processes and the swap file.
pub struct Key(SecretMemory);

impl Key {
    pub fn random() -> Self {
        Self::fill(crate::crypto::random)
    }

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

    /// A key for one purpose. Knowing it doesn't reveal this key, or those for other purposes.
    pub fn derive(&self, purpose: &str) -> Self {
        self.combine(&[], purpose)
    }

    /// A key that takes both this key and `other` to work out.
    pub fn combine(&self, other: &[u8], purpose: &str) -> Self {
        let info = [purpose.as_bytes()];
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, other).extract(self.bytes());
        Self::fill(|own| {
            prk.expand(&info, hkdf::HKDF_SHA256)
                .and_then(|output| output.fill(own))
                .expect("the length is right for this hash");
        })
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        verify_slices_are_equal(self.bytes(), other.bytes()).is_ok()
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

        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                let (own, other): (&$borrowed, &$borrowed) = (&self.0, &other.0);
                verify_slices_are_equal(own.as_ref(), other.as_ref()).is_ok()
            }
        }

        impl Eq for $name {}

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
            Key::random(),
            SecretString::from("hunter2"),
            SecretBytes::from(&b"hunter2"[..])
        );
        assert_eq!(text, "Key(..)SecretString(..)SecretBytes(..)");
    }

    #[test]
    fn keys_for_different_purposes_differ() {
        let key = Key::random();
        assert_eq!(key.derive("a"), key.derive("a"));
        assert_ne!(key.derive("a"), key.derive("b"));
        assert_ne!(key.combine(b"x", "a"), key.combine(b"y", "a"));
        assert_ne!(key.derive("a"), key);
    }
}
