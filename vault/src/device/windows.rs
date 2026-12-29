//! Windows: the security chip (TPM) protects the device secret, or else the person's account.
//!
//! The chip holds an RSA key that never leaves it, and Windows keeps it apart for each person.
//! Microsoft doesn't document which paddings its provider for the chip has. OAEP with SHA-256 is
//! part of the TPM 2.0 standard, and a secret is only kept if the chip can open it again.

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    GetLastError, LocalFree, NTE_BAD_KEY_STATE, NTE_BAD_KEYSET, NTE_NO_KEY, NTE_NOT_FOUND,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_OAEP_PADDING_INFO, BCRYPT_RSA_ALGORITHM, BCRYPT_SHA256_ALGORITHM, CRYPT_INTEGER_BLOB,
    CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData, MS_PLATFORM_CRYPTO_PROVIDER,
    NCRYPT_HANDLE, NCRYPT_LENGTH_PROPERTY, NCRYPT_PAD_OAEP_FLAG, NCRYPT_SILENT_FLAG,
    NCryptCreatePersistedKey, NCryptDecrypt, NCryptDeleteKey, NCryptEncrypt, NCryptFinalizeKey,
    NCryptFreeObject, NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty,
};
use windows_sys::core::PCWSTR;
use zeroize::{Zeroize, Zeroizing};

use super::{Protection, exact_key};
use crate::crypto::random_array;
use crate::secret::Key;
use crate::{Error, Result};

const RSA_BITS: u32 = 2048;
const RSA_SIZE: usize = RSA_BITS as usize / 8;
/// Tells apart the keys of several vaults, or of one that got a new secret.
const NAME_SIZE: usize = 16;

/// Other programs must know this to use DPAPI on the file. It isn't secret, but it stops general
/// tools that open everything they find.
const DPAPI_CONTEXT: &[u8] = b"RustyBrowser device secret";

pub fn seal(key: &Key) -> Result<(Protection, Zeroizing<Vec<u8>>)> {
    // There may be no chip, or it may fail only now: see `seal_with_chip`.
    seal_with_chip(key).or_else(|_| {
        let sealed = dpapi(Direction::Protect, key.bytes())?;
        Ok((Protection::Account, sealed))
    })
}

/// For a secret that only the account protects: a later start can try this, and replace the file
/// if it works. The key stays the same, so nothing else changes. A chip can take many seconds to
/// make a key, so the person shouldn't have to wait for this.
pub fn seal_with_chip(key: &Key) -> Result<(Protection, Zeroizing<Vec<u8>>)> {
    let sealed = seal_with(MS_PLATFORM_CRYPTO_PROVIDER, key)?;
    Ok((Protection::Chip, Zeroizing::new(sealed)))
}

pub fn unseal(protection: Protection, sealed: &[u8]) -> Result<Key> {
    match protection {
        Protection::Chip => {
            let (name, sealed) = sealed
                .split_first_chunk::<NAME_SIZE>()
                .filter(|(_, sealed)| sealed.len() == RSA_SIZE)
                .ok_or(Error::Damaged("the size of the device secret"))?;
            let provider = open_provider(MS_PLATFORM_CRYPTO_PROVIDER)?;
            decrypt(&open_key(&provider, name)?, sealed)
        }
        Protection::Account => exact_key(&dpapi(Direction::Unprotect, sealed)?),
        // The file comes from another system.
        Protection::FileOnly => Err(Error::WrongKey),
    }
}

fn seal_with(provider: PCWSTR, key: &Key) -> Result<Vec<u8>> {
    let provider = open_provider(provider)?;
    let name: [u8; NAME_SIZE] = random_array();
    let sealing_key = make_key(&provider, &name)?;
    let result = encrypt(&sealing_key, key.bytes()).and_then(|sealed| {
        // Open it in the same way as at the next start.
        if decrypt(&open_key(&provider, &name)?, &sealed)? != *key {
            return Err(Error::WrongKey);
        }
        Ok([&name[..], &sealed].concat())
    });
    if result.is_err() {
        sealing_key.delete();
    }
    result
}

/// A provider or a key.
struct Handle(NCRYPT_HANDLE);

impl Handle {
    /// Removes a key for good.
    fn delete(self) {
        // SAFETY: the handle is open.
        if unsafe { NCryptDeleteKey(self.0, NCRYPT_SILENT_FLAG) } == 0 {
            // That has closed the handle too.
            std::mem::forget(self);
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is open, and this value owns it.
        unsafe { NCryptFreeObject(self.0) };
    }
}

/// `name` must be one of the constants of Windows.
fn open_provider(name: PCWSTR) -> Result<Handle> {
    let mut provider = 0;
    // SAFETY: the constants all end with a zero.
    checked(unsafe { NCryptOpenStorageProvider(&mut provider, name, 0) })?;
    Ok(Handle(provider))
}

fn make_key(provider: &Handle, name: &[u8; NAME_SIZE]) -> Result<Handle> {
    let name = key_name(name);
    let mut key = 0;
    // Without the flag for keys of the whole computer, the key belongs to this person.
    // SAFETY: both names end with a zero.
    checked(unsafe {
        NCryptCreatePersistedKey(
            provider.0,
            &mut key,
            BCRYPT_RSA_ALGORITHM,
            name.as_ptr(),
            0,
            0,
        )
    })?;
    let key = Handle(key);
    let bits = RSA_BITS.to_ne_bytes();
    // SAFETY: the length is a 32-bit number, as this property should be. The name is a constant.
    checked(unsafe {
        NCryptSetProperty(
            key.0,
            NCRYPT_LENGTH_PROPERTY,
            bits.as_ptr(),
            bits.len() as u32,
            NCRYPT_SILENT_FLAG,
        )
    })?;
    // Keys can't be exported unless that is asked for, and those of a chip not even then.
    // SAFETY: the handle is a key that isn't finished yet.
    checked(unsafe { NCryptFinalizeKey(key.0, NCRYPT_SILENT_FLAG) })?;
    Ok(key)
}

fn open_key(provider: &Handle, name: &[u8; NAME_SIZE]) -> Result<Handle> {
    let name = key_name(name);
    let mut key = 0;
    // SAFETY: the name ends with a zero.
    let status =
        unsafe { NCryptOpenKey(provider.0, &mut key, name.as_ptr(), 0, NCRYPT_SILENT_FLAG) };
    if [NTE_BAD_KEYSET, NTE_NO_KEY, NTE_NOT_FOUND].contains(&status) {
        return Err(Error::WrongKey);
    }
    checked(status)?;
    Ok(Handle(key))
}

fn key_name(name: &[u8; NAME_SIZE]) -> Vec<u16> {
    format!("RustyBrowser vault {:032x}\0", u128::from_be_bytes(*name))
        .encode_utf16()
        .collect()
}

fn padding() -> BCRYPT_OAEP_PADDING_INFO {
    BCRYPT_OAEP_PADDING_INFO {
        pszAlgId: BCRYPT_SHA256_ALGORITHM,
        pbLabel: null_mut(),
        cbLabel: 0,
    }
}

fn encrypt(key: &Handle, plain: &[u8]) -> Result<Vec<u8>> {
    let padding = padding();
    let mut sealed = vec![0; RSA_SIZE];
    let mut size = 0;
    // SAFETY: the pointers and sizes belong together, and the kind of padding matches the flag.
    checked(unsafe {
        NCryptEncrypt(
            key.0,
            plain.as_ptr(),
            plain.len() as u32,
            (&raw const padding).cast(),
            sealed.as_mut_ptr(),
            sealed.len() as u32,
            &mut size,
            NCRYPT_PAD_OAEP_FLAG | NCRYPT_SILENT_FLAG,
        )
    })?;
    if size as usize != RSA_SIZE {
        return Err(Error::Unsupported("the security chip"));
    }
    Ok(sealed)
}

fn decrypt(key: &Handle, sealed: &[u8]) -> Result<Key> {
    let padding = padding();
    // Larger than needed, as some providers want room for the padding.
    let mut plain = Zeroizing::new(vec![0; RSA_SIZE]);
    let mut size = 0;
    // SAFETY: the pointers and sizes belong together, and the kind of padding matches the flag.
    checked(unsafe {
        NCryptDecrypt(
            key.0,
            sealed.as_ptr(),
            sealed.len() as u32,
            (&raw const padding).cast(),
            plain.as_mut_ptr(),
            plain.len() as u32,
            &mut size,
            NCRYPT_PAD_OAEP_FLAG | NCRYPT_SILENT_FLAG,
        )
    })?;
    exact_key(plain.get(..size as usize).unwrap_or_default())
}

/// For calls of NCrypt, which return zero or the error itself.
fn checked(status: i32) -> Result<()> {
    if status != 0 {
        return Err(Error::Io(io::Error::from_raw_os_error(status)));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Direction {
    Protect,
    Unprotect,
}

fn dpapi(direction: Direction, data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    // The structure has no version for data that is only read, so both of these point to
    // something that Windows doesn't change.
    let blob = |data: &[u8]| CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let (input, context) = (blob(data), blob(DPAPI_CONTEXT));
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the pointers and sizes belong together, everything lives until the calls return,
    // and neither changes its input. Everything that is null may be left out.
    let result = unsafe {
        match direction {
            Direction::Protect => CryptProtectData(
                &input,
                null(),
                &context,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            ),
            Direction::Unprotect => CryptUnprotectData(
                &input,
                null_mut(),
                &context,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            ),
        }
    };
    if result == 0 || output.pbData.is_null() {
        // SAFETY: only reads the error of the call above.
        return Err(dpapi_error(unsafe { GetLastError() }));
    }
    // SAFETY: Windows has put that many bytes there, and nothing else uses them.
    let own = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let copy = Zeroizing::new(own.to_vec());
    own.zeroize();
    // SAFETY: the memory came from Windows, which says to free it like this. It isn't used after.
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(copy)
}

/// Microsoft documents hardly any errors for DPAPI. This one is known from other accounts and
/// computers, which lack the key that encrypted the secret. Any other error may be temporary: a
/// missing file, for example, can mean that Windows hasn't loaded the person's profile.
fn dpapi_error(error: u32) -> Error {
    let error = error as i32;
    if error == NTE_BAD_KEY_STATE {
        return Error::WrongKey;
    }
    // Not `into`: that makes NotFound of a missing file, which stands for a missing secret.
    Error::Io(io::Error::from_raw_os_error(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_wrong_account_or_computer_is_a_wrong_key() {
        use windows_sys::Win32::Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_NOT_ENOUGH_MEMORY, ERROR_PATH_NOT_FOUND,
        };

        assert!(matches!(
            dpapi_error(NTE_BAD_KEY_STATE as u32),
            Error::WrongKey
        ));
        // At a first start, NotFound would even lead to a new secret.
        for other in [
            ERROR_FILE_NOT_FOUND,
            ERROR_PATH_NOT_FOUND,
            ERROR_INVALID_DATA,
            ERROR_NOT_ENOUGH_MEMORY,
        ] {
            assert!(matches!(dpapi_error(other), Error::Io(_)), "{other}");
        }
    }

    /// The computers that run the tests may have no chip, so this can't be left to `seal`.
    #[test]
    fn the_account_protects_too() {
        let key = Key::random();
        let sealed = dpapi(Direction::Protect, key.bytes()).unwrap();
        assert!(!sealed.windows(8).any(|part| part == &key.bytes()[..8]));
        assert!(unseal(Protection::Account, &sealed).unwrap() == key);

        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        for bad in [&changed[..], &sealed[..sealed.len() - 1], b""] {
            assert!(matches!(
                unseal(Protection::Account, bad),
                Err(Error::Io(_) | Error::WrongKey)
            ));
        }
    }

    /// The same calls as for the chip, but with the provider that every Windows has. Wine, which
    /// can run the other tests, lacks this kind of padding.
    #[test]
    fn a_provider_seals_and_opens() {
        use windows_sys::Win32::Security::Cryptography::MS_KEY_STORAGE_PROVIDER;

        let key = Key::random();
        let sealed = seal_with(MS_KEY_STORAGE_PROVIDER, &key).unwrap();
        assert_eq!(sealed.len(), NAME_SIZE + RSA_SIZE);
        let (name, sealed) = sealed.split_first_chunk().unwrap();
        let provider = open_provider(MS_KEY_STORAGE_PROVIDER).unwrap();
        let mut changed = sealed.to_vec();
        changed[RSA_SIZE - 1] ^= 1;
        let sealing_key = open_key(&provider, name).unwrap();
        let (good, bad) = (
            decrypt(&sealing_key, sealed),
            decrypt(&sealing_key, &changed),
        );
        sealing_key.delete();
        assert!(good.unwrap() == key);
        assert!(bad.is_err());
        assert!(matches!(open_key(&provider, name), Err(Error::WrongKey)));
    }

    /// Most test computers have no chip. Then the caller has to be told, so that the old file stays.
    #[test]
    fn the_chip_can_take_over_later() {
        let key = Key::random();
        let old = dpapi(Direction::Protect, key.bytes()).unwrap();
        let same = unseal(Protection::Account, &old).unwrap();
        match seal_with_chip(&same) {
            Ok((protection, sealed)) => {
                assert_eq!(protection, Protection::Chip);
                assert!(unseal(protection, &sealed).unwrap() == key);
                let (name, _) = sealed.split_first_chunk().unwrap();
                let provider = open_provider(MS_PLATFORM_CRYPTO_PROVIDER).unwrap();
                open_key(&provider, name).unwrap().delete();
            }
            Err(error) => eprintln!("SKIPPED, no chip: {error}"),
        }
    }

    #[test]
    fn a_key_that_this_chip_lacks_is_an_error() {
        let sealed = [7; NAME_SIZE + RSA_SIZE];
        assert!(unseal(Protection::Chip, &sealed).is_err());
        assert!(unseal(Protection::Chip, &sealed[1..]).is_err());
    }
}
