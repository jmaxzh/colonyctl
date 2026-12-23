use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use colonyctl_platform::PlatformError;

use crate::db::DbError;

/// Errors from starting, running and stopping the hub.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HubError {
    /// The operation is not implemented yet (M1a scaffolding; names the operation).
    #[error("{0} is not implemented yet")]
    NotImplemented(&'static str),
    /// [`crate::HubOptions`] or the configuration it carries cannot be used (for example
    /// an API address that is not `127.0.0.1`).
    #[error("invalid hub options: {0}")]
    InvalidOptions(String),
    /// A platform operation failed, including [`PlatformError::Locked`]: another hub uses
    /// the data directory.
    #[error(transparent)]
    Platform(#[from] PlatformError),
    /// The database could not be opened or migrated.
    #[error(transparent)]
    Db(#[from] DbError),
    /// A listener could not be bound.
    #[error("cannot listen on {addr}: {source}")]
    Bind {
        /// The address.
        addr: SocketAddr,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A file operation failed.
    #[error("{operation} {}: {source}", path.display())]
    Io {
        /// What was attempted.
        operation: &'static str,
        /// The path concerned.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The hub is shutting down or has shut down.
    #[error("the hub has shut down")]
    ShutDown,
}
