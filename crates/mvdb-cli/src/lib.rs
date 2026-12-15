//! MiniVecDB knowledge base: the application layer on top of the SQL,
//! full-text and vector crates.
//!
//! ```text
//!  Markdown / PDF / text ─► chunk ─► embed ─┬─► SQL tables (documents, passages)
//!                                           └─► SearchIndex (BM25 + HNSW)
//!  question ─► hybrid search ─► top passages ─► prompt with numbered sources ─► LLM ─► answer [1][2]
//! ```
//!
//! The same [`Kb`] is used by the `mvdb` command line and by the TCP
//! [`server`], which speaks the binary protocol in [`protocol`].

pub mod chunk;
pub mod client;
pub mod embed;
mod http;
pub mod kb;
pub mod llm;
pub mod protocol;
pub mod server;

pub use embed::Embedder;
pub use kb::{Answer, DocInfo, ImportReport, Kb, Outcome, SearchHit, Stats};
pub use llm::Llm;

use std::fmt;

/// Errors from the knowledge-base layer.
#[derive(Debug)]
pub enum Error {
    /// SQL layer error.
    Sql(mvdb_sql::Error),
    /// Storage engine error.
    Storage(mvdb_storage::Error),
    /// File or socket error.
    Io(std::io::Error),
    /// HTTP call to an embedder or LLM failed.
    Http(String),
    /// Bad configuration (embedder/LLM spec, mismatched embedder).
    Config(String),
    /// Malformed protocol message or unexpected server reply.
    Protocol(String),
    /// Error reported by a remote server.
    Remote {
        /// Error code (see [`protocol::code`]).
        code: u16,
        /// Message.
        message: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sql(e) => write!(f, "{e}"),
            Error::Storage(e) => write!(f, "storage: {e}"),
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Http(m) => write!(f, "http: {m}"),
            Error::Config(m) => write!(f, "config: {m}"),
            Error::Protocol(m) => write!(f, "protocol: {m}"),
            Error::Remote { code, message } => write!(f, "server error {code}: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<mvdb_sql::Error> for Error {
    fn from(e: mvdb_sql::Error) -> Self {
        Error::Sql(e)
    }
}

impl From<mvdb_storage::Error> for Error {
    fn from(e: mvdb_storage::Error) -> Self {
        Error::Storage(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Result alias.
pub type Result<T> = std::result::Result<T, Error>;
