use std::io;
use std::path::PathBuf;

use colonyctl_platform::PlatformError;
use colonyctl_runtimes::RuntimeError;

use crate::db::DbError;

/// Errors from starting, running and stopping the node program.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NodeError {
    /// The operation is not implemented yet (M1a scaffolding; names the operation).
    #[error("{0} is not implemented yet")]
    NotImplemented(&'static str),
    /// [`crate::NodeOptions`] cannot be used (for example a `hub_url` that is not a
    /// `ws://` URL).
    #[error("invalid node options: {0}")]
    InvalidOptions(String),
    /// A platform operation failed, including [`PlatformError::Locked`]: another node
    /// program uses the data directory.
    #[error(transparent)]
    Platform(#[from] PlatformError),
    /// The node database could not be opened or migrated.
    #[error(transparent)]
    Db(#[from] DbError),
    /// A runtime failed.
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    /// The secrets file cannot be read or is malformed.
    #[error("secrets file {}: {message}", path.display())]
    Secrets {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        message: String,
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
    /// The node program is shutting down or has shut down.
    #[error("the node program has shut down")]
    ShutDown,
}
