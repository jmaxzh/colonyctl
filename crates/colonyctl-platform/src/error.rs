use std::io;
use std::path::PathBuf;

/// Errors from platform operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PlatformError {
    /// Neither `COLONYCTL_HOME` nor the user's local data directory is available.
    #[error(
        "no data directory: set COLONYCTL_HOME or make the user's local data directory available"
    )]
    NoDataDir,
    /// A file system operation failed.
    #[error("{operation} {}: {source}", path.display())]
    Io {
        /// What was attempted, for example `write`.
        operation: &'static str,
        /// The path concerned.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// An operating system call failed.
    #[error("{operation}: {source}")]
    Os {
        /// What was attempted, for example `OpenProcess`.
        operation: &'static str,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A process could not be started.
    #[error("cannot start `{program}`: {source}")]
    Spawn {
        /// The program.
        program: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// Another process holds the data directory's lock (another hub or node program uses
    /// the same data directory).
    #[error("{} is locked by another colonyctl process using the same data directory", path.display())]
    Locked {
        /// The lock file.
        path: PathBuf,
    },
    /// A command of the operating system failed.
    #[error("`{command}` {problem}")]
    Command {
        /// The command, for example `schtasks /Create`.
        command: String,
        /// How it ended and what it printed.
        problem: String,
    },
    /// colonyctl does not start programs at login on this platform.
    #[error("colonyctl installs nothing on this platform; run the program yourself")]
    NoService,
    /// The process tree did not end within the time allowed.
    #[error("the process tree of pid {pid} was still running after {waited_ms} ms")]
    TreeStillRunning {
        /// The root process.
        pid: u32,
        /// How long was waited.
        waited_ms: u64,
    },
}

impl PlatformError {
    pub(crate) fn io(operation: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            operation,
            path: path.into(),
            source,
        }
    }

    pub(crate) fn os(operation: &'static str, source: io::Error) -> Self {
        Self::Os { operation, source }
    }

    #[cfg(windows)]
    pub(crate) fn last_os(operation: &'static str) -> Self {
        Self::os(operation, io::Error::last_os_error())
    }
}
