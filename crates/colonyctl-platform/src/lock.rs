//! Exclusive locks on a data directory, so that only one hub and only one node program
//! use a data directory at a time.
//!
//! The node's event stream generation tells stale connections of one stream apart; it
//! cannot keep a second process from using the same outbox and launch records. A second
//! node program on the same data directory would bump the generation, start its own
//! stream and, worse, treat the first program's running attempts as left over from a
//! crash and kill them. The lock prevents that: a program that cannot take it refuses to
//! start, and only the lock holder runs crash recovery.
//!
//! The lock is an operating system file lock (`LockFileEx` on Windows, `flock` on Unix)
//! on a file in the data directory, held for the lifetime of the program. The operating
//! system releases it when the process ends, also when it is killed. `colonyctl up`
//! (hub with its built-in node) holds both locks.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::PlatformError;

/// The lock file of the hub in its data directory.
pub const HUB_LOCK_FILE_NAME: &str = "hub.lock";

/// The lock file of the node program in its data directory.
pub const NODE_LOCK_FILE_NAME: &str = "node.lock";

/// An exclusive lock on a data directory, released when dropped (or when the process
/// ends).
#[derive(Debug)]
pub struct DataDirLock {
    file: File,
    path: PathBuf,
}

impl DataDirLock {
    /// Takes the lock `file_name` in `data_dir` without waiting. Fails with
    /// [`PlatformError::Locked`] when another process holds it. The data directory is
    /// created if missing. The holder's process id is written into the file for people.
    pub fn acquire(data_dir: &Path, file_name: &str) -> Result<Self, PlatformError> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PlatformError::io("create directory", data_dir, e))?;
        let path = data_dir.join(file_name);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| PlatformError::io("open", &path, e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(PlatformError::Locked { path }),
            Err(TryLockError::Error(e)) => return Err(PlatformError::io("lock", &path, e)),
        }
        // Best effort: the pid is for people only; the lock is what counts.
        let _ = file
            .set_len(0)
            .and_then(|()| writeln!(file, "{}", std::process::id()));
        Ok(Self { file, path })
    }

    /// The lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DataDirLock {
    fn drop(&mut self) {
        // Closing the file releases the lock too; unlocking first makes it immediate.
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_until_the_first_lets_go() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let first =
            DataDirLock::acquire(dir.path(), NODE_LOCK_FILE_NAME).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            DataDirLock::acquire(dir.path(), NODE_LOCK_FILE_NAME),
            Err(PlatformError::Locked { .. })
        ));
        // The hub's lock is separate, so `colonyctl up` can hold both.
        let hub =
            DataDirLock::acquire(dir.path(), HUB_LOCK_FILE_NAME).unwrap_or_else(|e| panic!("{e}"));
        drop(first);
        assert!(DataDirLock::acquire(dir.path(), NODE_LOCK_FILE_NAME).is_ok());
        assert!(hub.path().ends_with(HUB_LOCK_FILE_NAME));
    }
}
