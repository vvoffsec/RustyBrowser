//! Windows Hello. It keeps an RSA key for the vault, in the security chip if there is one. The
//! public half seals without a prompt. Using the private half makes Windows ask for the face, the
//! finger or the PIN.
//!
//! The usual way for apps, `KeyCredentialManager`, doesn't fit: it only signs, so sealing would
//! need a prompt too, and that prompt can't show our reason or belong to our window. This one uses
//! the same keys through NCrypt, as KeePassWinHello has done for years. Microsoft documents
//! neither the form of the names nor the property `NgcCacheType`, so this keeps to the calls and
//! flags that are known to work.
//!
//! Windows doesn't keep the programs of one person apart here. Another one can use the vault's key,
//! with a prompt that looks the same, and can delete or replace it. None of that opens the vault,
//! because it takes the sealed key too, which never leaves this process:
//! - Using the key, or having replaced it with one whose private half is known: there is nothing
//!   to open with it.
//! - Replaced or deleted after `seal`: opening fails, and the master password is needed.
//! - Replaced with one that doesn't always ask: `check` refuses it, and `open` demands a new check
//!   by the person anyway.

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    ERROR_CANCELLED, GetLastError, NTE_BAD_KEYSET, NTE_NO_KEY, NTE_NOT_FOUND, NTE_USER_CANCELLED,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_RSA_ALGORITHM, MS_NGC_KEY_STORAGE_PROVIDER, NCRYPT_ALLOW_DECRYPT_FLAG,
    NCRYPT_ALLOW_KEY_IMPORT_FLAG, NCRYPT_ALLOW_SIGNING_FLAG, NCRYPT_FLAGS, NCRYPT_HANDLE,
    NCRYPT_KEY_USAGE_PROPERTY, NCRYPT_LENGTH_PROPERTY, NCRYPT_OVERWRITE_KEY_FLAG,
    NCRYPT_PAD_PKCS1_FLAG, NCRYPT_PIN_CACHE_IS_GESTURE_REQUIRED_PROPERTY, NCRYPT_SILENT_FLAG,
    NCRYPT_USE_CONTEXT_PROPERTY, NCRYPT_WINDOW_HANDLE_PROPERTY, NCryptCreatePersistedKey,
    NCryptDecrypt, NCryptEncrypt, NCryptFinalizeKey, NCryptFreeObject, NCryptGetProperty,
    NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::{BOOL, HRESULT, PCWSTR, s, w};
use zeroize::Zeroizing;

use super::Method;
use crate::harden::person;
use crate::secret::Key;
use crate::{Error, Result, crypto};

const RSA_BITS: u32 = 2048;
const RSA_SIZE: usize = RSA_BITS as usize / 8;

/// From KeePassWinHello, as Microsoft's headers lack them. A key of this type asks for the person
/// at every use, and not only if Windows hasn't seen them for a while. Some versions of Windows only
/// know the second name.
const CACHE_TYPE: [PCWSTR; 2] = [w!("NgcCacheType"), w!("NgcCacheTypeProperty")];
const ALWAYS_ASK: u32 = 1;

const CLOSED: Error = Error::Refused("the prompt was closed");

const CONTEXT: &[u8] = b"RustyBrowser presence";

#[derive(Default)]
pub struct Sealed {
    /// The key of `sealed`, locked with RSA. PKCS #1 is the only padding that Windows Hello is
    /// known to take. It doesn't reliably notice changes, so `sealed` has to.
    wrapped: Vec<u8>,
    sealed: Vec<u8>,
}

pub fn find() -> Option<Method> {
    open_key(NCRYPT_SILENT_FLAG)
        .ok()
        .map(|_| Method::WindowsHello)
}

pub fn can_set_up() -> bool {
    find().is_none() && hello_works().unwrap_or(false)
}

pub fn set_up(reason: &str, window: isize) -> Result<Method> {
    // Replaces a key only if it doesn't pass the check, so that it doesn't matter how often this
    // is called.
    if find().is_none() {
        // Otherwise Windows might start setting up a PIN.
        if !hello_works()? {
            return Err(Error::Unsupported("Windows Hello"));
        }
        make_key(reason, window)?;
        open_key(NCRYPT_SILENT_FLAG)?;
    }
    Ok(Method::WindowsHello)
}

pub fn seal(key: &Key) -> Result<Sealed> {
    seal_with(&open_key(NCRYPT_SILENT_FLAG)?, key)
}

pub fn open(sealed: &Sealed, reason: &str, window: isize) -> Result<Key> {
    let hello = open_key(0)?;
    hello.set_prompt(reason, window)?;
    // Even if the person has just confirmed something else.
    hello.set_number(NCRYPT_PIN_CACHE_IS_GESTURE_REQUIRED_PROPERTY, 1)?;
    open_with(&hello, sealed)
}

fn seal_with(hello: &Handle, key: &Key) -> Result<Sealed> {
    let wrapping_key = Key::random();
    Ok(Sealed {
        wrapped: encrypt(hello, wrapping_key.bytes())?,
        sealed: crypto::seal(&wrapping_key, CONTEXT, key.bytes()),
    })
}

fn open_with(hello: &Handle, sealed: &Sealed) -> Result<Key> {
    let wrapping_key = decrypt(hello, &sealed.wrapped)?;
    let key = crypto::open(&wrapping_key, CONTEXT, &sealed.sealed)?;
    Key::from_slice(key.reveal()).ok_or(Error::WrongKey)
}

/// A provider or a key.
struct Handle(NCRYPT_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is open, and this value owns it.
        unsafe { NCryptFreeObject(self.0) };
    }
}

impl Handle {
    /// `name` must be a constant.
    fn set(&self, name: PCWSTR, value: &[u8]) -> Result<()> {
        // SAFETY: the handle is open, the constants all end with a zero, and the pointer and the
        // size are those of `value`.
        checked(unsafe { NCryptSetProperty(self.0, name, value.as_ptr(), value.len() as u32, 0) })
    }

    /// As for `set`.
    fn set_number(&self, name: PCWSTR, value: u32) -> Result<()> {
        self.set(name, &value.to_ne_bytes())
    }

    /// As for `set`.
    fn number(&self, name: PCWSTR) -> Result<u32> {
        let mut value = [0; 4];
        let mut size = 0;
        // SAFETY: as in `set`, and Windows writes no more than the size of `value`.
        checked(unsafe {
            NCryptGetProperty(
                self.0,
                name,
                value.as_mut_ptr(),
                value.len() as u32,
                &mut size,
                0,
            )
        })?;
        if size as usize != value.len() {
            return Err(Error::Unsupported("this version of Windows Hello"));
        }
        Ok(u32::from_ne_bytes(value))
    }

    fn set_prompt(&self, reason: &str, window: isize) -> Result<()> {
        if window != 0 {
            // The prompt works without it, but may open behind the window. No reason to fail.
            let _ = self.set(NCRYPT_WINDOW_HANDLE_PROPERTY, &window.to_ne_bytes());
        }
        let reason: Vec<u8> = (reason.encode_utf16().chain([0]))
            .flat_map(u16::to_ne_bytes)
            .collect();
        self.set(NCRYPT_USE_CONTEXT_PROPERTY, &reason)
    }
}

/// `name` must be a constant.
fn open_provider(name: PCWSTR) -> Result<Handle> {
    let mut provider = 0;
    // SAFETY: the constants all end with a zero.
    checked(unsafe { NCryptOpenStorageProvider(&mut provider, name, 0) })?;
    Ok(Handle(provider))
}

/// The vault's key in Windows Hello, if it's one that `make_key` could have made. `flags` can forbid
/// prompts.
fn open_key(flags: NCRYPT_FLAGS) -> Result<Handle> {
    let provider = open_provider(MS_NGC_KEY_STORAGE_PROVIDER)?;
    let name = key_name()?;
    let mut key = 0;
    // SAFETY: the name ends with a zero.
    checked(unsafe { NCryptOpenKey(provider.0, &mut key, name.as_ptr(), 0, flags) })?;
    let key = Handle(key);
    check(&key)?;
    Ok(key)
}

/// Whether nobody could know the private half, and using it always takes the person.
fn check(key: &Handle) -> Result<()> {
    let may_be_known = key.number(NCRYPT_KEY_USAGE_PROPERTY)? & NCRYPT_ALLOW_KEY_IMPORT_FLAG != 0;
    let [name, other] = CACHE_TYPE;
    let cache_type = key.number(name).or_else(|_| key.number(other))?;
    if may_be_known || cache_type != ALWAYS_ASK {
        return Err(Error::Damaged("the vault's key in Windows Hello"));
    }
    Ok(())
}

/// Shows a prompt.
fn make_key(reason: &str, window: isize) -> Result<()> {
    let provider = open_provider(MS_NGC_KEY_STORAGE_PROVIDER)?;
    let key = {
        let name = key_name()?;
        // SAFETY: the name ends with a zero.
        unsafe { new_key(&provider, name.as_ptr(), NCRYPT_OVERWRITE_KEY_FLAG) }?
    };
    // The vault never signs, but this pair is known to work.
    let usage = NCRYPT_ALLOW_DECRYPT_FLAG | NCRYPT_ALLOW_SIGNING_FLAG;
    key.set_number(NCRYPT_KEY_USAGE_PROPERTY, usage)?;
    let [name, other] = CACHE_TYPE;
    (key.set_number(name, ALWAYS_ASK)).or_else(|_| key.set_number(other, ALWAYS_ASK))?;
    key.set_prompt(reason, window)?;
    // SAFETY: the handle is a key that isn't finished yet.
    checked(unsafe { NCryptFinalizeKey(key.0, 0) })
}

/// Isn't finished yet.
///
/// # Safety
/// `name` is null or ends with a zero.
unsafe fn new_key(provider: &Handle, name: PCWSTR, flags: NCRYPT_FLAGS) -> Result<Handle> {
    let mut key = 0;
    // SAFETY: the provider is open, and the caller promises that the name is fine.
    checked(unsafe {
        NCryptCreatePersistedKey(provider.0, &mut key, BCRYPT_RSA_ALGORITHM, name, 0, flags)
    })?;
    let key = Handle(key);
    key.set_number(NCRYPT_LENGTH_PROPERTY, RSA_BITS)?;
    Ok(key)
}

/// Always the same for one person, so that keys don't pile up. Windows Hello wants the person's
/// number first.
fn key_name() -> Result<Vec<u16>> {
    let rest = "//RustyBrowser//vault\0".encode_utf16();
    Ok(person()?.into_iter().chain(rest).collect())
}

/// Whether the person has set up Windows Hello.
fn hello_works() -> Result<bool> {
    type IsAvailable = unsafe extern "system" fn(*mut BOOL) -> HRESULT;

    // Loaded only now, because versions of Windows from before 2019 don't have it, and the vault
    // has to start there too.
    // SAFETY: both names end with a zero, and the library stays loaded. The function has this type
    // in Microsoft's webauthn.h.
    let is_available: IsAvailable = unsafe {
        let library = LoadLibraryExW(w!("webauthn.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() {
            return Err(Error::Io(io::Error::from_raw_os_error(
                GetLastError() as i32
            )));
        }
        let name = s!("WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable");
        let function = GetProcAddress(library, name).ok_or(Error::Unsupported("Windows Hello"))?;
        std::mem::transmute(function)
    };
    let mut available = 0;
    // SAFETY: the pointer is to a whole `BOOL`.
    checked(unsafe { is_available(&mut available) })?;
    Ok(available != 0)
}

fn encrypt(key: &Handle, plain: &[u8]) -> Result<Vec<u8>> {
    let mut wrapped = vec![0; RSA_SIZE];
    let mut size = 0;
    // SAFETY: the pointers and sizes belong together, and this padding needs no more information.
    checked(unsafe {
        NCryptEncrypt(
            key.0,
            plain.as_ptr(),
            plain.len() as u32,
            null(),
            wrapped.as_mut_ptr(),
            wrapped.len() as u32,
            &mut size,
            NCRYPT_PAD_PKCS1_FLAG,
        )
    })?;
    if size as usize != RSA_SIZE {
        return Err(Error::Unsupported("this kind of key in Windows Hello"));
    }
    Ok(wrapped)
}

/// Shows a prompt if the key is in Windows Hello.
fn decrypt(key: &Handle, wrapped: &[u8]) -> Result<Key> {
    // Larger than needed, as some providers want room for the padding.
    let mut plain = Zeroizing::new(vec![0; RSA_SIZE]);
    let mut size = 0;
    // SAFETY: as in `encrypt`.
    checked(unsafe {
        NCryptDecrypt(
            key.0,
            wrapped.as_ptr(),
            wrapped.len() as u32,
            null(),
            plain.as_mut_ptr(),
            plain.len() as u32,
            &mut size,
            NCRYPT_PAD_PKCS1_FLAG,
        )
    })?;
    (plain.get(..size as usize).and_then(Key::from_slice)).ok_or(Error::WrongKey)
}

/// For calls that return zero or the error itself.
fn checked(status: HRESULT) -> Result<()> {
    /// `ERROR_CANCELLED`, in the form that such calls return.
    const CANCELLED: HRESULT = (0x8007_0000 | ERROR_CANCELLED) as HRESULT;

    match status {
        0 => Ok(()),
        NTE_USER_CANCELLED | CANCELLED => Err(CLOSED),
        NTE_NO_KEY | NTE_BAD_KEYSET | NTE_NOT_FOUND => Err(Error::NotFound),
        _ => Err(Error::Io(io::Error::from_raw_os_error(status))),
    }
}

#[cfg(test)]
impl Sealed {
    pub fn change(&mut self) {
        *self.sealed.last_mut().unwrap() ^= 1;
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::Foundation::{NTE_BAD_DATA, NTE_PERM};
    use windows_sys::Win32::Security::Cryptography::MS_KEY_STORAGE_PROVIDER;

    use super::*;

    /// The same calls, but with the provider that every Windows has, which never asks anyone. A key
    /// without a name is gone once it's closed.
    fn ordinary_key() -> Handle {
        let provider = open_provider(MS_KEY_STORAGE_PROVIDER).unwrap();
        // SAFETY: there is no name.
        let key = unsafe { new_key(&provider, null(), 0) }.unwrap();
        // SAFETY: the handle is a key that isn't finished yet.
        checked(unsafe { NCryptFinalizeKey(key.0, NCRYPT_SILENT_FLAG) }).unwrap();
        key
    }

    #[test]
    fn only_the_same_key_opens_what_it_sealed() {
        let (hello, key) = (ordinary_key(), Key::random());
        let sealed = seal_with(&hello, &key).unwrap();
        assert!(open_with(&hello, &sealed).unwrap() == key);
        assert!(open_with(&hello, &sealed).unwrap() == key);
        assert!(open_with(&ordinary_key(), &sealed).is_err());
        for bytes in [&sealed.wrapped, &sealed.sealed] {
            assert!(!bytes.windows(8).any(|part| part == &key.bytes()[..8]));
        }
    }

    #[test]
    fn a_changed_or_cut_key_stays_closed() {
        let hello = ordinary_key();
        let sealed = || seal_with(&hello, &Key::random()).unwrap();
        let changes: [fn(&mut Sealed); 6] = [
            Sealed::change,
            |sealed| sealed.wrapped[RSA_SIZE - 1] ^= 1,
            |sealed| sealed.wrapped.truncate(RSA_SIZE - 1),
            |sealed| sealed.sealed.truncate(20),
            |sealed| sealed.wrapped.clear(),
            |sealed| sealed.sealed.clear(),
        ];
        for (number, change) in changes.iter().enumerate() {
            let mut sealed = sealed();
            change(&mut sealed);
            assert!(open_with(&hello, &sealed).is_err(), "change {number}");
        }
        // The parts of two sealed keys don't fit together.
        let mixed = Sealed {
            wrapped: sealed().wrapped,
            sealed: sealed().sealed,
        };
        assert!(matches!(open_with(&hello, &mixed), Err(Error::WrongKey)));
    }

    #[test]
    fn a_key_that_never_asks_is_not_accepted() {
        assert!(check(&ordinary_key()).is_err());
    }

    #[test]
    fn closing_the_prompt_is_not_a_failure() {
        for closed in [NTE_USER_CANCELLED, 0x8007_04C7_u32 as i32] {
            assert!(matches!(checked(closed), Err(Error::Refused(_))));
        }
        for missing in [NTE_NO_KEY, NTE_BAD_KEYSET, NTE_NOT_FOUND] {
            assert!(matches!(checked(missing), Err(Error::NotFound)));
        }
        for other in [NTE_PERM, NTE_BAD_DATA, 1] {
            assert!(matches!(checked(other), Err(Error::Io(_))));
        }
        assert!(checked(0).is_ok());
    }

    #[test]
    fn the_name_is_fixed_and_belongs_to_the_person() {
        let name = String::from_utf16(&key_name().unwrap()).unwrap();
        let person = name.strip_suffix("//RustyBrowser//vault\0").unwrap();
        assert!(person.starts_with("S-1-5-"), "{person}");
        assert_eq!(key_name().unwrap(), key_name().unwrap());
    }
}
