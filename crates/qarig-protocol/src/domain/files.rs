use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::Sha256Digest;

/// The most files and directories that go with one job.
pub const MAX_JOB_FILES: usize = 32;

/// The largest file that goes with a job, also the bundle of [`LocalCode`].
pub const MAX_JOB_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The most commits the bundle of [`LocalCode`] may build on.
pub const MAX_REQUIRED_COMMITS: usize = 64;

/// The most changed files [`LocalChanges`] names.
pub const MAX_CHANGED_FILES: usize = 100;

/// The ref a bundle of [`LocalCode`] carries its commit under.
pub const SNAPSHOT_REF: &str = "refs/qarig/snapshot";

/// A file or directory of the dispatching machine that goes with a job into the job's
/// worktree. Its content was uploaded before the dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct JobFile {
    /// Its name: one path component that means the same file on every platform.
    pub name: String,
    /// The digest of the content; of a directory, of its archive (POSIX `ustar`).
    pub sha256: Sha256Digest,
    /// The size of the content or the archive in bytes.
    pub size: u64,
    /// Whether it is a directory.
    #[serde(default)]
    pub directory: bool,
    /// Whether it is a program (Unix; the archive says so of the files of a directory).
    #[serde(default)]
    pub executable: bool,
}

/// The code of a working directory on the dispatching machine as it was at dispatch, with
/// what is not pushed and not committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalCode {
    /// The commit to check out: the one checked out there or, with uncommitted changes, a
    /// commit made of them on top of it that is on no branch. The same content always gives
    /// the same commit.
    pub commit: String,
    /// The commits the bundle builds on; nodes get them from the repository's remote.
    pub requires: Vec<String>,
    /// The digest of the uploaded git bundle, which holds the commit as [`SNAPSHOT_REF`].
    pub bundle: Sha256Digest,
    /// Its size in bytes.
    pub bundle_size: u64,
    /// What the code is, for people.
    pub changes: LocalChanges,
}

/// How [`LocalCode`] differs from what is pushed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalChanges {
    /// The commit that was checked out.
    pub base: String,
    /// Its branch, if it was one.
    pub branch: Option<String>,
    /// How many commits up to `base` were not pushed.
    pub unpushed_commits: u32,
    /// The files with changes that were not committed, at most [`MAX_CHANGED_FILES`].
    pub changed_files: Vec<String>,
    /// How many there are.
    pub changed_count: u32,
}
