//! Touch ID. For each sealed key, the Secure Enclave makes a new key of its own, whose private half
//! never leaves it. The public half seals without a prompt. Using the private half makes the system
//! ask for the finger.
//!
//! These keys aren't permanent: nothing goes into the Keychain, which would need an entitlement
//! from a paid developer account. The system gives the vault the private half encrypted for this
//! one Secure Enclave, and forgets it. So other programs have nothing to ask for or replace.

use std::io;
use std::ptr::null_mut;
use std::sync::{Mutex, PoisonError};

use objc2::rc::{Retained, autoreleasepool};
use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFError, CFNumber, CFRetained, CFString, CFType,
    kCFAllocatorNull,
};
use objc2_foundation::NSString;
use objc2_local_authentication::{LAContext, LAError, LAPolicy};
use objc2_security::{
    SecAccessControl, SecAccessControlCreateFlags, SecKey, errSecUserCanceled,
    kSecAttrAccessControl, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, kSecAttrIsPermanent,
    kSecAttrKeySizeInBits, kSecAttrKeyType, kSecAttrKeyTypeECSECPrimeRandom, kSecAttrTokenID,
    kSecAttrTokenIDSecureEnclave,
    kSecKeyAlgorithmECIESEncryptionCofactorVariableIVX963SHA256AESGCM, kSecPrivateKeyAttrs,
    kSecUseAuthenticationContext,
};

use super::Method;
use crate::secret::{KEY_SIZE, Key};
use crate::{Error, Result};

const CLOSED: Error = Error::Refused("the prompt was closed");

/// Empty while a prompt is open, and after a check whose outcome isn't clear. Then only the master
/// password helps.
#[derive(Default)]
pub struct Sealed(Mutex<Option<Locked>>);

struct Locked {
    private: CFRetained<SecKey>,
    /// The system remembers here that the person was there, and doesn't ask again. So a context is
    /// good for one opened key.
    context: Retained<LAContext>,
    data: Vec<u8>,
}

// SAFETY: neither object belongs to a thread, and the only one that uses them at a time is the one
// that has taken them out of the `Mutex`.
unsafe impl Send for Locked {}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: may be called at any time.
        unsafe { self.context.invalidate() };
    }
}

pub fn find() -> Option<Method> {
    // Says no if there is no finger, after too many wrong tries, and while the laptop is closed.
    // SAFETY: a plain question, on a new context.
    autoreleasepool(|_| unsafe {
        LAContext::new().canEvaluatePolicy_error(LAPolicy::DeviceOwnerAuthenticationWithBiometrics)
    })
    .is_ok()
    .then_some(Method::TouchId)
}

/// Each sealed key gets a key of its own, so there is nothing to set up.
pub fn can_set_up() -> bool {
    false
}

pub fn set_up(_reason: &str, _window: isize) -> Result<Method> {
    find().ok_or(Error::Unsupported("Touch ID"))
}

pub fn seal(key: &Key) -> Result<Sealed> {
    Ok(Sealed(Mutex::new(Some(lock(key)?))))
}

/// The prompt doesn't belong to a window on macOS.
pub fn open(sealed: &Sealed, reason: &str, _window: isize) -> Result<Key> {
    open_with(sealed, reason, lock)
}

/// `lock` locks the key again for the next time.
fn open_with(sealed: &Sealed, reason: &str, lock: fn(&Key) -> Result<Locked>) -> Result<Key> {
    let place = || sealed.0.lock().unwrap_or_else(PoisonError::into_inner);
    // A statement of its own, so that nobody has to wait for the prompt of somebody else.
    let locked = place().take();
    let locked = locked.ok_or(Error::WrongKey)?;
    match locked.open(reason) {
        Ok(key) => {
            // If this fails, the next time needs the master password.
            *place() = lock(&key).ok();
            Ok(key)
        }
        Err((error, still_asks)) => {
            *place() = still_asks.then_some(locked);
            Err(error)
        }
    }
}

fn lock(key: &Key) -> Result<Locked> {
    autoreleasepool(|_| {
        // SAFETY: has no conditions.
        let context = unsafe { LAContext::new() };
        let private = make_key(&context)?;
        Locked::new(private, context, key)
    })
}

/// A key in the Secure Enclave that works only with one of the fingers that are known now. Who
/// learns the password of the Mac and adds their own finger gets nothing.
fn make_key(context: &LAContext) -> Result<CFRetained<SecKey>> {
    let mut error = null_mut();
    // SAFETY: the constant is one of those for this, and the last pointer can take an error.
    let access = unsafe {
        SecAccessControl::with_flags(
            None,
            kSecAttrAccessibleWhenUnlockedThisDeviceOnly.as_ref(),
            SecAccessControlCreateFlags::PrivateKeyUsage
                | SecAccessControlCreateFlags::BiometryCurrentSet,
            &mut error,
        )
    };
    let access = access.ok_or_else(|| failure(error).0)?;
    let context: *const LAContext = context;
    // SAFETY: a dictionary only keeps and releases its values, in a way that works for every object.
    let context: &CFType = unsafe { &*context.cast() };
    // SAFETY: constants of the system.
    unsafe {
        new_key(
            &[
                (kSecAttrTokenID, kSecAttrTokenIDSecureEnclave.as_ref()),
                (kSecUseAuthenticationContext, context),
            ],
            &[(kSecAttrAccessControl, (*access).as_ref())],
        )
    }
}

type Attribute<'a> = (&'a CFString, &'a CFType);

/// # Safety
/// The values have the types that the system wants for these attributes.
unsafe fn new_key(more: &[Attribute], private: &[Attribute]) -> Result<CFRetained<SecKey>> {
    let dictionary = |attributes: &[Attribute]| {
        let (keys, values): (Vec<_>, Vec<_>) = attributes.iter().copied().unzip();
        CFDictionary::from_slices(&keys, &values)
    };
    let bits = CFNumber::new_i32(256);
    let mut error = null_mut();
    // SAFETY: the names are constants of the system, the values here have the documented types, and
    // the caller promises that for the others. The last pointer can take an error.
    let key = unsafe {
        let not_permanent = (kSecAttrIsPermanent, CFBoolean::new(false).as_ref());
        let private = dictionary(&[private, &[not_permanent]].concat());
        let kind = [
            (kSecAttrKeyType, kSecAttrKeyTypeECSECPrimeRandom.as_ref()),
            (kSecAttrKeySizeInBits, (*bits).as_ref()),
            (kSecPrivateKeyAttrs, (*private).as_ref()),
        ];
        SecKey::new_random_key(dictionary(&[&kind, more].concat()).as_opaque(), &mut error)
    };
    key.ok_or_else(|| failure(error).0)
}

impl Locked {
    /// Doesn't ask the person anything.
    fn new(private: CFRetained<SecKey>, context: Retained<LAContext>, key: &Key) -> Result<Self> {
        let plain = key.bytes();
        let mut error = null_mut();
        // SAFETY: `plain` outlives the data, which borrows it and doesn't free it, so that no copy
        // of the key stays behind. The last pointer can take an error.
        let data = unsafe {
            let plain = CFData::with_bytes_no_copy(
                None,
                plain.as_ptr(),
                plain.len() as isize,
                kCFAllocatorNull,
            );
            let (Some(public), Some(plain)) = (private.public_key(), plain) else {
                return Err(Error::Unsupported("this Secure Enclave"));
            };
            public.encrypted_data(
                kSecKeyAlgorithmECIESEncryptionCofactorVariableIVX963SHA256AESGCM,
                &plain,
                &mut error,
            )
        };
        let data = data.ok_or_else(|| failure(error).0)?.to_vec();
        Ok(Self {
            private,
            context,
            data,
        })
    }

    /// Shows a prompt if the key is in the Secure Enclave. An error comes with whether the next try
    /// will surely ask the person again.
    fn open(&self, reason: &str) -> std::result::Result<Key, (Error, bool)> {
        autoreleasepool(|_| {
            let mut error = null_mut();
            // SAFETY: the last pointer can take an error. The rest has no conditions.
            let plain = unsafe {
                self.context.setLocalizedReason(&NSString::from_str(reason));
                // No button for the password of the Mac, which couldn't open the key.
                self.context
                    .setLocalizedFallbackTitle(Some(&NSString::new()));
                self.private.decrypted_data(
                    kSecKeyAlgorithmECIESEncryptionCofactorVariableIVX963SHA256AESGCM,
                    &CFData::from_bytes(&self.data),
                    &mut error,
                )
            };
            take(plain.ok_or_else(|| failure(error))?).map_err(|error| (error, false))
        })
    }
}

/// Wipes `plain`, which must be new and known to nobody else.
fn take(plain: CFRetained<CFData>) -> Result<Key> {
    if plain.len() != KEY_SIZE {
        return Err(Error::WrongKey);
    }
    // SAFETY: the system has just made these bytes in ordinary memory for us, and nobody else looks
    // at them. The length was checked.
    let bytes = unsafe { &mut *plain.byte_ptr().cast_mut().cast::<[u8; KEY_SIZE]>() };
    Ok(Key::take(bytes))
}

/// Takes over the error that a call has left. Also says whether the check of the person itself
/// ended without a yes, so that the next one asks again.
fn failure(error: *mut CFError) -> (Error, bool) {
    let Some(error) = std::ptr::NonNull::new(error) else {
        return (Error::Unsupported("this Secure Enclave"), false);
    };
    // SAFETY: calls that fail leave an error that the caller has to release.
    let error = unsafe { CFRetained::from_raw(error) };
    let domain = error.domain().map(|domain| domain.to_string());
    explain(&domain.unwrap_or_default(), error.code())
}

fn explain(domain: &str, code: isize) -> (Error, bool) {
    // From TKError.h. The other names are in the bindings.
    const TOKEN_CANCELED: isize = -4;

    let closed = match domain {
        "com.apple.LocalAuthentication" => {
            code == LAError::UserCancel.0 || code == LAError::UserFallback.0
        }
        "CryptoTokenKit" => code == TOKEN_CANCELED,
        "NSOSStatusErrorDomain" => code == errSecUserCanceled as isize,
        _ => false,
    };
    if closed {
        return (CLOSED, true);
    }
    let error = Error::Io(io::Error::other(format!("{domain} error {code}")));
    (error, domain == "com.apple.LocalAuthentication")
}

#[cfg(test)]
impl Sealed {
    pub fn change(&mut self) {
        let locked = self.0.get_mut().unwrap().as_mut().unwrap();
        *locked.data.last_mut().unwrap() ^= 1;
    }
}

#[cfg(test)]
mod tests {
    use objc2_security::kSecUseDataProtectionKeychain;

    use super::*;

    /// The same calls, but with a key in ordinary memory, which never asks anyone.
    fn lock_without_enclave(key: &Key) -> Result<Locked> {
        // SAFETY: the value has the documented type. Creating a context has no conditions. This
        // attribute selects the modern kind of key, as the Secure Enclave does by itself.
        unsafe {
            let modern = (kSecUseDataProtectionKeychain, CFBoolean::new(true).as_ref());
            Locked::new(new_key(&[modern], &[])?, LAContext::new(), key)
        }
    }

    fn seal(key: &Key) -> Sealed {
        Sealed(Mutex::new(Some(lock_without_enclave(key).unwrap())))
    }

    fn open(sealed: &Sealed) -> Result<Key> {
        open_with(sealed, "test", lock_without_enclave)
    }

    fn data(sealed: &Sealed) -> Option<Vec<u8>> {
        sealed
            .0
            .lock()
            .unwrap()
            .as_ref()
            .map(|own| own.data.clone())
    }

    #[test]
    fn a_key_opens_more_than_once_but_never_with_the_same_lock() {
        let key = Key::random();
        let sealed = seal(&key);
        let first = data(&sealed).unwrap();
        assert!(!first.windows(8).any(|part| part == &key.bytes()[..8]));
        assert!(open(&sealed).unwrap() == key);
        let second = data(&sealed).unwrap();
        // They start with a public key of 65 bytes for this one time.
        assert_ne!(first[..65], second[..65]);
        assert!(open(&sealed).unwrap() == key);
    }

    #[test]
    fn a_changed_or_cut_key_stays_closed() {
        let changes: [fn(&mut Vec<u8>); 4] = [
            |data| *data.last_mut().unwrap() ^= 1,
            |data| data[70] ^= 1,
            |data| data.truncate(data.len() - 1),
            Vec::clear,
        ];
        for (number, change) in changes.iter().enumerate() {
            let mut sealed = seal(&Key::random());
            change(&mut sealed.0.get_mut().unwrap().as_mut().unwrap().data);
            assert!(open(&sealed).is_err(), "change {number}");
            // The person may have confirmed, so another try could open it without a prompt.
            assert!(matches!(open(&sealed), Err(Error::WrongKey)));
        }
    }

    #[test]
    fn another_key_does_not_open_it() {
        let (mut one, other) = (seal(&Key::random()), seal(&Key::random()));
        one.0.get_mut().unwrap().as_mut().unwrap().data = data(&other).unwrap();
        assert!(open(&one).is_err());
    }

    #[test]
    fn nothing_opens_if_it_cannot_be_locked_again() {
        let key = Key::random();
        let sealed = seal(&key);
        let opened = open_with(&sealed, "test", |_| Err(Error::Unsupported("a test")));
        assert!(opened.unwrap() == key);
        assert!(matches!(open(&sealed), Err(Error::WrongKey)));
    }

    #[test]
    fn closing_the_prompt_is_not_a_failure() {
        for (domain, code) in [
            ("com.apple.LocalAuthentication", -2),
            ("com.apple.LocalAuthentication", -3),
            ("CryptoTokenKit", -4),
            ("NSOSStatusErrorDomain", -128),
        ] {
            let (error, still_asks) = explain(domain, code);
            assert!(matches!(error, Error::Refused(_)) && still_asks, "{domain}");
        }
        // Too many wrong tries: the person wasn't there, so the key may stay.
        let (error, still_asks) = explain("com.apple.LocalAuthentication", -8);
        assert!(matches!(error, Error::Io(_)) && still_asks);
        // The key didn't fit, maybe after a yes.
        let (error, still_asks) = explain("NSOSStatusErrorDomain", -26275);
        assert!(matches!(error, Error::Io(_)) && !still_asks);
    }
}
