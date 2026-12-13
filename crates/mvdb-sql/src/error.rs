//! Error type for the SQL layer.

use std::fmt;

/// Anything that can go wrong running SQL.
#[derive(Debug)]
pub enum Error {
    /// Syntax error.
    Parse(String),
    /// Unknown table/column, type mismatch, constraint violation...
    Semantic(String),
    /// Error from the storage engine.
    Storage(mvdb_storage::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Parse(m) => write!(f, "parse error: {m}"),
            Error::Semantic(m) => write!(f, "error: {m}"),
            Error::Storage(e) => write!(f, "storage: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<mvdb_storage::Error> for Error {
    fn from(e: mvdb_storage::Error) -> Self {
        Error::Storage(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Storage(mvdb_storage::Error::Io(e))
    }
}

/// Result alias.
pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn sem<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Semantic(msg.into()))
}
