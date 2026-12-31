//! What a release says about itself, with the signatures of its makers.
//!
//! It's a text, an empty line, and then a signature for each key:
//!
//! ```text
//! RustyBrowser 0.2.0
//! x86_64-windows 45678901 <SHA-256 in hexadecimal digits>
//! ```
//!
//! Each signature is two in one, and both have to be right: ML-DSA-87, which a quantum computer can't
//! forge, and Ed25519, in case somebody finds a flaw in the newer kind. If the key ever changes, a
//! release has a signature for the old key and one for the new key, so that older versions still
//! take it.

use aws_lc_rs::signature::{ED25519, ML_DSA_87, UnparsedPublicKey};

use crate::versions::Version;

pub const ML_DSA_KEY: usize = 2592;
pub const ML_DSA_SIGNATURE: usize = 4627;
const ED25519_SIGNATURE: usize = 64;

/// The file for one system.
#[derive(Debug, PartialEq, Eq)]
pub struct Update {
    pub version: Version,
    pub size: u64,
    /// In hexadecimal digits.
    pub sha256: String,
}

impl Update {
    /// Nothing if it isn't signed with `key`, or has no file for `system`.
    pub fn read(data: &[u8], key: &[u8], system: &str) -> Option<Self> {
        let end = data.windows(2).position(|pair| pair == b"\n\n")?;
        let (text, signatures) = (&data[..end], &data[end + 2..]);
        let mut signatures = signatures.chunks(ML_DSA_SIGNATURE + ED25519_SIGNATURE);
        // Nothing in the text counts before this.
        if !signatures.any(|signature| is_signed(text, key, signature)) {
            return None;
        }
        let mut lines = str::from_utf8(text).ok()?.lines();
        let version = Version::parse(lines.next()?.strip_prefix("RustyBrowser ")?)?;
        lines.find_map(|line| {
            let mut parts = line.split(' ');
            if parts.next()? != system {
                return None;
            }
            let size = parts.next()?.parse().ok()?;
            let sha256 = parts.next()?.into();
            Some(Self {
                version,
                size,
                sha256,
            })
        })
    }
}

fn is_signed(text: &[u8], key: &[u8], signature: &[u8]) -> bool {
    let Some((ml_dsa_key, ed25519_key)) = key.split_at_checked(ML_DSA_KEY) else {
        return false;
    };
    let Some((ml_dsa, ed25519)) = signature.split_at_checked(ML_DSA_SIGNATURE) else {
        return false;
    };
    (UnparsedPublicKey::new(&ML_DSA_87, ml_dsa_key).verify(text, ml_dsa)).is_ok()
        && (UnparsedPublicKey::new(&ED25519, ed25519_key).verify(text, ed25519)).is_ok()
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};

    use super::*;

    const TEXT: &str = "RustyBrowser 0.2.0\nx86_64-linux 12 aa\nx86_64-windows 34 bb";

    struct Keys(PqdsaKeyPair, Ed25519KeyPair);

    impl Keys {
        fn new(seed: u8) -> Self {
            Self(
                PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[seed; 32]).unwrap(),
                Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap(),
            )
        }

        fn public(&self) -> Vec<u8> {
            [self.0.public_key().as_ref(), self.1.public_key().as_ref()].concat()
        }

        fn sign(&self, text: &str) -> Vec<u8> {
            let mut signature = vec![0; ML_DSA_SIGNATURE];
            self.0.sign(text.as_bytes(), &mut signature).unwrap();
            [&signature, self.1.sign(text.as_bytes()).as_ref()].concat()
        }
    }

    fn file(text: &str, signatures: &[Vec<u8>]) -> Vec<u8> {
        [text.as_bytes(), b"\n\n", &signatures.concat()].concat()
    }

    #[test]
    fn each_system_gets_its_own_file() {
        let keys = Keys::new(1);
        let data = file(TEXT, &[keys.sign(TEXT)]);
        let read = |system| Update::read(&data, &keys.public(), system);
        let windows = read("x86_64-windows").unwrap();
        assert_eq!(windows.version, Version::parse("0.2.0").unwrap());
        assert_eq!((windows.size, &*windows.sha256), (34, "bb"));
        assert_eq!(read("x86_64-linux").unwrap().size, 12);
        assert_eq!(read("aarch64-macos"), None);
    }

    #[test]
    fn a_change_anywhere_is_noticed() {
        let keys = Keys::new(1);
        let data = file(TEXT, &[keys.sign(TEXT)]);
        let read = |data: &[u8]| Update::read(data, &keys.public(), "x86_64-linux");
        assert!(read(&data).is_some());
        // All of the text, and enough of both signatures.
        for place in (0..TEXT.len() + 2).chain((TEXT.len() + 2..data.len()).step_by(97)) {
            let mut changed = data.clone();
            changed[place] ^= 1;
            assert_eq!(read(&changed), None, "{place}");
            assert_eq!(read(&data[..place]), None, "{place}");
        }
        assert_eq!(read(&data[..data.len() - 1]), None);
        assert_eq!(read(&[&data, &[0][..]].concat()), read(&data));
    }

    #[test]
    fn both_kinds_of_signature_have_to_be_right() {
        let (keys, other) = (Keys::new(1), Keys::new(2));
        let (right, wrong) = (keys.sign(TEXT), other.sign(TEXT));
        let read = |signature: Vec<u8>| {
            Update::read(&file(TEXT, &[signature]), &keys.public(), "x86_64-linux")
        };
        let mix =
            |one: &[u8], two: &[u8]| [&one[..ML_DSA_SIGNATURE], &two[ML_DSA_SIGNATURE..]].concat();
        assert!(read(mix(&right, &right)).is_some());
        assert!(read(mix(&right, &wrong)).is_none());
        assert!(read(mix(&wrong, &right)).is_none());
        assert!(read(Vec::new()).is_none());
        // A build without a key takes nothing.
        let data = file(TEXT, &[right]);
        assert_eq!(Update::read(&data, &[], "x86_64-linux"), None);
    }

    #[test]
    fn a_new_key_can_take_over() {
        let (old, new) = (Keys::new(1), Keys::new(2));
        let data = file(TEXT, &[old.sign(TEXT), new.sign(TEXT)]);
        for keys in [old, new] {
            assert!(Update::read(&data, &keys.public(), "x86_64-linux").is_some());
        }
        let stranger = Keys::new(3).public();
        assert_eq!(Update::read(&data, &stranger, "x86_64-linux"), None);
    }
}
