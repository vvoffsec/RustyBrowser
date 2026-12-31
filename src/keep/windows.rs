//! The key is in a file that Windows encrypts for the person's account (DPAPI). It's of no use on
//! another computer or to another account.

use std::path::Path;
use std::{fs, io, ptr, slice};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use zeroize::{Zeroize, Zeroizing};

use super::{Key, new_key};

pub fn key(folder: &Path) -> Result<Key, String> {
    let path = folder.join("key");
    match fs::read(&path) {
        Ok(sealed) => {
            let key = dpapi(&sealed, false)?;
            let key = key.as_slice().try_into().map(Zeroizing::new);
            key.map_err(|_| "the key is damaged".into())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let key = new_key()?;
            let sealed = dpapi(&*key, true)?;
            let new = folder.join("key.new");
            fs::write(&new, &*sealed)
                .and_then(|()| fs::rename(&new, &path))
                .map_err(|error| error.to_string())?;
            Ok(key)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn dpapi(data: &[u8], seals: bool) -> Result<Zeroizing<Vec<u8>>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        // Windows only reads it.
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let (none, flags) = (ptr::null_mut(), CRYPTPROTECT_UI_FORBIDDEN);
    // SAFETY: the input stays where it is until this returns, and all else may be left out.
    let is_done = unsafe {
        if seals {
            let (name, more) = (ptr::null(), ptr::null());
            CryptProtectData(&input, name, more, none, ptr::null(), flags, &mut output)
        } else {
            let (name, more) = (ptr::null_mut(), ptr::null());
            CryptUnprotectData(&input, name, more, none, ptr::null(), flags, &mut output)
        }
    };
    if is_done == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    // SAFETY: Windows made this much, and nobody else has it. It's wiped before it goes back.
    unsafe {
        let bytes = slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = Zeroizing::new(bytes.to_vec());
        bytes.zeroize();
        LocalFree(output.pbData.cast());
        Ok(copy)
    }
}
