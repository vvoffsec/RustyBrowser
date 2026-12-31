//! The key is in a file that Windows encrypts for the person's account (DPAPI). It's of no use on
//! another computer or to another account.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::{io, ptr, slice};

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER, LocalFree, NTE_BAD_KEY_STATE,
};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use zeroize::{Zeroize, Zeroizing};

use super::{KEY_LENGTH, Key, new_key, old};

pub fn key(folder: &Path) -> Result<Key, String> {
    let path = folder.join("key");
    match fs::read(&path) {
        Ok(sealed) => match dpapi(&sealed, false) {
            Ok(key) if key.len() == KEY_LENGTH => {
                let key = key.as_slice().try_into().map(Zeroizing::new);
                key.map_err(|_| "the key is damaged".into())
            }
            Err(error) if !is_lost(&error) => Err(error.to_string()),
            // Nothing opens it any more, and nothing could be kept without a new one.
            _ => {
                let free = old(&path).find(|path| !path.exists());
                let free = free.ok_or("too many old keys are there")?;
                fs::rename(&path, free).map_err(|error| error.to_string())?;
                make(folder, &path)
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => make(folder, &path),
        Err(error) => Err(error.to_string()),
    }
}

fn make(folder: &Path, path: &Path) -> Result<Key, String> {
    let key = new_key()?;
    let new = folder.join("key.new");
    let write = || {
        let mut file = File::create(&new)?;
        file.write_all(&dpapi(&*key, true)?)?;
        // Otherwise, the file could be empty after a power cut.
        file.sync_all()?;
        drop(file);
        fs::rename(&new, path)
    };
    write().map_err(|error| error.to_string())?;
    Ok(key)
}

/// Whether the key itself is damaged, or belongs to a password that somebody else has reset. Other
/// errors can go away.
fn is_lost(error: &io::Error) -> bool {
    let lost = [
        ERROR_INVALID_DATA as i32,
        ERROR_INVALID_PARAMETER as i32,
        NTE_BAD_KEY_STATE,
    ];
    error.raw_os_error().is_some_and(|it| lost.contains(&it))
}

fn dpapi(data: &[u8], seals: bool) -> io::Result<Zeroizing<Vec<u8>>> {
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
        return Err(io::Error::last_os_error());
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
