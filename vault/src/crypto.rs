//! Encryption, and turning a master password into a key. Everything goes through here, so that
//! there is one place to check.

use argon2::{Algorithm, Argon2, Params, Version};
use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::{digest, hkdf};
use icu_normalizer::ComposingNormalizerBorrowed;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::secret::{Key, SecretBytes, SecretString};
use crate::{Error, Result};

const TAG_SIZE: usize = 16;
/// What encryption adds to the size.
pub const OVERHEAD: usize = NONCE_LEN + TAG_SIZE;

pub fn random(bytes: &mut [u8]) {
    aws_lc_rs::rand::fill(bytes).expect("the system has no random numbers");
}

pub fn random_array<const SIZE: usize>() -> [u8; SIZE] {
    let mut bytes = [0; SIZE];
    random(&mut bytes);
    bytes
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    digest::digest(&digest::SHA256, data)
        .as_ref()
        .try_into()
        .expect("SHA-256 has 32 bytes")
}

impl Key {
    pub fn random() -> Self {
        Self::fill(random)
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

impl PartialEq for SecretString {
    fn eq(&self, other: &Self) -> bool {
        verify_slices_are_equal(self.reveal().as_bytes(), other.reveal().as_bytes()).is_ok()
    }
}

impl Eq for SecretString {}

impl PartialEq for SecretBytes {
    fn eq(&self, other: &Self) -> bool {
        verify_slices_are_equal(self.reveal(), other.reveal()).is_ok()
    }
}

impl Eq for SecretBytes {}

fn cipher(key: &Key) -> LessSafeKey {
    let key = UnboundKey::new(&AES_256_GCM_SIV, key.bytes()).expect("the key has the right size");
    LessSafeKey::new(key)
}

/// Encrypts `plain`. `context` says what it is and where it belongs. It isn't secret or stored,
/// but opening fails with any other context, so nothing can be passed off as something else.
pub fn seal(key: &Key, context: &[u8], plain: &[u8]) -> Vec<u8> {
    let nonce: [u8; NONCE_LEN] = random_array();
    let mut sealed = Vec::with_capacity(plain.len() + OVERHEAD);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(plain);
    let tag = cipher(key)
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(context),
            &mut sealed[NONCE_LEN..],
        )
        .expect("the data is far below the size limit");
    sealed.extend_from_slice(tag.as_ref());
    sealed
}

/// Decrypts what [`seal`] made. Fails with [`Error::WrongKey`] if anything is different: callers
/// that know the key is right should report [`Error::Damaged`] instead.
pub fn open(key: &Key, context: &[u8], sealed: &[u8]) -> Result<SecretBytes> {
    let (nonce, sealed) = sealed
        .split_first_chunk::<NONCE_LEN>()
        .ok_or(Error::WrongKey)?;
    let mut plain = Zeroizing::new(sealed.to_vec());
    let size = cipher(key)
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(context),
            &mut plain,
        )
        .map_err(|_| Error::WrongKey)?
        .len();
    plain.truncate(size);
    Ok(SecretBytes::new(std::mem::take(&mut *plain)))
}

/// Like [`seal`], but rounds the size up to a multiple of `step`, to hide the real one.
pub fn seal_padded(key: &Key, context: &[u8], plain: &[u8], step: usize) -> Vec<u8> {
    let size = (plain.len() + 4).next_multiple_of(step);
    let mut padded = Zeroizing::new(Vec::with_capacity(size));
    let length = u32::try_from(plain.len()).expect("the data is far below 4 GB");
    padded.extend_from_slice(&length.to_le_bytes());
    padded.extend_from_slice(plain);
    padded.resize(size, 0);
    seal(key, context, &padded)
}

/// Decrypts what [`seal_padded`] made.
pub fn open_padded(key: &Key, context: &[u8], sealed: &[u8]) -> Result<SecretBytes> {
    let padded = open(key, context, sealed)?;
    let (length, rest) = padded
        .reveal()
        .split_first_chunk::<4>()
        .ok_or(Error::Damaged("too short"))?;
    rest.get(..u32::from_le_bytes(*length) as usize)
        .map(SecretBytes::from)
        .ok_or(Error::Damaged("wrong length"))
}

/// How much work it takes to try one master password.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordCost {
    pub memory_kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

impl PasswordCost {
    /// The least that a new vault may use.
    pub const MINIMUM: Self = Self {
        memory_kib: 256 * 1024,
        passes: 3,
        lanes: 4,
    };

    /// Quick, for tests that aren't about the cost.
    #[cfg(any(test, feature = "test-prompts"))]
    pub const FOR_TESTS: Self = Self {
        memory_kib: 64,
        passes: 1,
        lanes: 1,
    };

    /// A file from elsewhere can't make the vault use up all memory, or hang.
    const MOST_MEMORY_KIB: u32 = 4 * 1024 * 1024;
    const MOST_PASSES: u32 = 64;
    const MOST_LANES: u32 = 64;
}

/// The same letters can be other bytes on another system, such as é in one piece, or as e and an
/// accent. This makes them the same everywhere (Unicode calls it NFKC).
pub fn normalized(password: &SecretString) -> SecretString {
    let characters =
        || ComposingNormalizerBorrowed::new_nfkc().normalize_iter(password.reveal().chars());
    // Never grows, which would leave a copy behind.
    let mut text = String::with_capacity(characters().map(char::len_utf8).sum());
    characters().for_each(|character| text.push(character));
    SecretString::new(text)
}

/// Turns a master password into a key with Argon2id.
pub fn password_key(password: &SecretString, salt: &[u8; 16], cost: PasswordCost) -> Result<Key> {
    if cost.memory_kib > PasswordCost::MOST_MEMORY_KIB
        || cost.passes > PasswordCost::MOST_PASSES
        || cost.lanes > PasswordCost::MOST_LANES
    {
        return Err(Error::Damaged("password settings"));
    }
    let params = Params::new(cost.memory_kib, cost.passes, cost.lanes, None)
        .map_err(|_| Error::Damaged("password settings"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut result = Ok(());
    let key = Key::fill(|own| {
        result = argon2.hash_password_into(password.reveal().as_bytes(), salt, own);
    });
    result.map_err(|_| Error::Unsupported("enough free memory for the master password"))?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_only_with_the_same_key_and_context() {
        let key = Key::random();
        let sealed = seal(&key, b"item 1", b"secret");
        assert_eq!(open(&key, b"item 1", &sealed).unwrap().reveal(), b"secret");
        assert!(open(&key, b"item 2", &sealed).is_err());
        assert!(open(&Key::random(), b"item 1", &sealed).is_err());
        for place in 0..sealed.len() {
            let mut changed = sealed.clone();
            changed[place] ^= 1;
            assert!(open(&key, b"item 1", &changed).is_err());
            assert!(open(&key, b"item 1", &sealed[..place]).is_err());
        }
    }

    #[test]
    fn padding_hides_the_length() {
        let key = Key::random();
        let sizes = [0, 1, 100, 252].map(|size| {
            let plain = vec![7; size];
            let sealed = seal_padded(&key, b"", &plain, 256);
            assert_eq!(open_padded(&key, b"", &sealed).unwrap().reveal(), plain);
            sealed.len()
        });
        assert_eq!(sizes, [256 + OVERHEAD; 4]);
        assert_eq!(seal_padded(&key, b"", &[7; 253], 256).len(), 512 + OVERHEAD);
    }

    #[test]
    fn password_keys_depend_on_everything() {
        let cost = PasswordCost::FOR_TESTS;
        let key = |password: &str, salt| password_key(&password.into(), &salt, cost).unwrap();
        assert_eq!(key("a", [1; 16]), key("a", [1; 16]));
        assert_ne!(key("a", [1; 16]), key("b", [1; 16]));
        assert_ne!(key("a", [1; 16]), key("a", [2; 16]));
        let greedy = PasswordCost {
            memory_kib: u32::MAX,
            ..cost
        };
        assert!(password_key(&"a".into(), &[1; 16], greedy).is_err());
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
