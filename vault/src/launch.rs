//! Starting the vault from the browser, and the private connection between the two.
//!
//! The connection has no name that another program could open. The vault inherits it, together
//! with nothing else: no open files, a short list of environment variables, and a folder that
//! only the system can write to.

use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use zeroize::Zeroizing;

use crate::{Error, Result};

#[cfg_attr(unix, path = "launch/unix.rs")]
#[cfg_attr(windows, path = "launch/windows.rs")]
mod system;

pub use system::Child;
#[cfg(all(test, unix))]
pub use system::connection_for_tests;

/// The largest message, in bytes.
pub const MESSAGE_LIMIT: usize = 2 * 1024 * 1024;

/// Tells the vault that it has a connection, and on Windows where.
const VARIABLE: &str = "RUSTYBROWSER_VAULT_CONNECTION";

/// How long the vault gets to finish by itself once the browser lets go of it.
const TIME_TO_FINISH: Duration = Duration::from_secs(2);

/// The vault, from the browser's side. Dropping it closes the connection and ends the vault.
///
/// The fields can be taken apart, for example to share the connection between threads. The vault
/// ends with `child`, even if the connection is still in use. If the browser ends without
/// dropping `child`, the system ends the vault, on Windows at once. So wait for the answer to
/// the last request that matters.
#[derive(Debug)]
pub struct Vault {
    // Dropped in this order, so the vault can finish before it's made to end.
    pub connection: Connection,
    pub child: Child,
}

/// Starts the vault. `program` is the full path, so that no search can find another one.
pub fn start(program: &Path) -> Result<Vault> {
    if !program.is_absolute() {
        return Err(Error::Refused("the path of the vault isn't complete"));
    }
    system::start(program)
}

/// Takes the connection to the browser that started this vault. Works once, and only if there is
/// one, so a vault that was started by hand is of no use. A program could still imitate the
/// browser: see [`check_parent`].
pub fn connect() -> Result<Connection> {
    static TAKEN: AtomicBool = AtomicBool::new(false);

    let value = std::env::var(VARIABLE)
        .map_err(|_| Error::Refused("the vault can only be started by the browser"))?;
    if TAKEN.swap(true, Ordering::Relaxed) {
        return Err(Error::Refused("the connection is already in use"));
    }
    system::connect(&value)
}

/// Checks that the program that started this one is in the same folder, as the browser is.
///
/// This only stops simple misuse. It doesn't prove that the browser is the real one, or that it
/// isn't hacked: another program of the same person can start the real browser and take it over,
/// put itself in the folder if the person may write there, or use one that is there already, such
/// as a shell in `/usr/bin`. Once builds are signed, Windows and macOS should check the signature
/// of the browser too. What really protects the items is that the vault asks the person.
///
/// Call this before the vault limits which files and processes it can see.
pub fn check_parent() -> Result<()> {
    const REFUSED: Error = Error::Refused("the vault wasn't started by the browser");

    // The attack tests start the vault themselves.
    if cfg!(feature = "test-prompts") {
        return Ok(());
    }
    let (own, parent) = system::own_and_parent_program().map_err(|_| REFUSED)?;
    let folder = |program: &Path| program.parent()?.canonicalize().ok();
    match (folder(&own), folder(&parent)) {
        (Some(own), Some(parent)) if own == parent => Ok(()),
        _ => Err(REFUSED),
    }
}

/// Carries messages both ways. One thread can send while another receives.
#[derive(Debug)]
pub struct Connection {
    // Empty after a failure: nobody knows where the next message would begin.
    input: Mutex<Option<system::Stream>>,
    output: Mutex<Option<system::Stream>>,
}

impl Connection {
    fn new(input: system::Stream, output: system::Stream) -> Self {
        Self {
            input: Mutex::new(Some(input)),
            output: Mutex::new(Some(output)),
        }
    }

    /// Waits until the system has taken the whole message, not until the other side has read it.
    pub fn send(&self, message: &[u8]) -> Result<()> {
        let length = u32::try_from(message.len())
            .ok()
            .filter(|_| message.len() <= MESSAGE_LIMIT)
            .ok_or(Error::Refused("the message is too large"))?;
        use_stream(&self.output, |stream| {
            stream.write_all(&length.to_le_bytes())?;
            Ok(stream.write_all(message)?)
        })
    }

    /// Waits for a message. `None` when the other side has closed the connection or ended.
    pub fn receive(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        use_stream(&self.input, read_message)
    }
}

fn use_stream<T>(
    stream: &Mutex<Option<system::Stream>>,
    action: impl FnOnce(&mut system::Stream) -> Result<T>,
) -> Result<T> {
    let mut place = stream.lock().unwrap_or_else(PoisonError::into_inner);
    let mut stream = place.take().ok_or(Error::Damaged("the connection"))?;
    let result = action(&mut stream);
    if result.is_ok() {
        *place = Some(stream);
    }
    result
}

fn read_message(stream: &mut system::Stream) -> Result<Option<Zeroizing<Vec<u8>>>> {
    const CUT_OFF: Error = Error::Damaged("a message was cut off");

    let mut length = [0; 4];
    let read = loop {
        match stream.read(&mut length) {
            // Unix says "reset" if the other side ended without reading everything.
            Err(error) if error.kind() == ErrorKind::ConnectionReset => break 0,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            result => break result?,
        }
    };
    if read == 0 {
        return Ok(None);
    }
    let rest = length.get_mut(read..).unwrap_or_default();
    stream.read_exact(rest).map_err(|_| CUT_OFF)?;

    // Before making room for it.
    let length = u32::from_le_bytes(length) as usize;
    if length > MESSAGE_LIMIT {
        return Err(Error::Damaged("a message is too large"));
    }
    let mut message = Zeroizing::new(vec![0; length]);
    stream.read_exact(&mut message).map_err(|_| CUT_OFF)?;
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn received(bytes: &[u8]) -> (Connection, Result<Option<Zeroizing<Vec<u8>>>>) {
        let (connection, mut other_side) = system::connection_for_tests();
        other_side.write_all(bytes).unwrap();
        drop(other_side);
        let result = connection.receive();
        (connection, result)
    }

    #[test]
    fn ends_between_messages() {
        let (connection, first) = received(b"\x02\0\0\0hi\0\0\0\0");
        assert_eq!(**first.unwrap().unwrap(), *b"hi");
        assert_eq!(**connection.receive().unwrap().unwrap(), *b"");
        assert!(connection.receive().unwrap().is_none());
        assert!(connection.receive().unwrap().is_none());
    }

    #[test]
    fn cut_off_messages_are_errors() {
        for bytes in [&b"\x02"[..], b"\x02\0\0", b"\x02\0\0\0", b"\x02\0\0\0h"] {
            let (connection, result) = received(bytes);
            assert!(matches!(result, Err(Error::Damaged(_))), "{bytes:?}");
            assert!(connection.receive().is_err(), "goes on after an error");
        }
    }

    #[test]
    fn too_large_messages_are_errors() {
        for length in [MESSAGE_LIMIT as u32 + 1, u32::MAX] {
            let mut bytes = length.to_le_bytes().to_vec();
            bytes.extend_from_slice(b"\x02\0\0\0hi");
            let (connection, result) = received(&bytes);
            assert!(matches!(
                result,
                Err(Error::Damaged("a message is too large"))
            ));
            assert!(connection.receive().is_err(), "goes on after an error");
        }
    }
}
