//! What can go wrong. Messages never contain anything secret.

use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// The key doesn't fit: a wrong password or code, or a security chip of another computer.
    WrongKey,
    /// The key fits, but the contents were changed, cut off or mixed up.
    Damaged(&'static str),
    /// The request can't be allowed.
    Refused(&'static str),
    /// The vault is locked.
    Locked,
    /// There is no such item or file.
    NotFound,
    /// The system doesn't support something that the vault needs.
    Unsupported(&'static str),
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongKey => formatter.write_str("the password or code doesn't fit"),
            Self::Damaged(what) => write!(formatter, "damaged: {what}"),
            Self::Refused(why) => write!(formatter, "refused: {why}"),
            Self::Locked => formatter.write_str("the vault is locked"),
            Self::NotFound => formatter.write_str("not found"),
            Self::Unsupported(what) => write!(formatter, "not supported on this system: {what}"),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::NotFound {
            Self::NotFound
        } else {
            Self::Io(error)
        }
    }
}
