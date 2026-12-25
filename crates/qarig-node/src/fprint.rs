//! The environment fingerprint of an attempt (architecture §9.6, ADR 0023).
//!
//! While the agent starts, the node gathers the parts that do not depend on the agent
//! ([`gather`]): qarig's version, the operating system, the runtime, an HMAC of the
//! agent executable's path with the installation's key (`welcome.accountHmacKey`; a
//! plain digest of a path such as `C:\Users\<name>\...` is reversed by trying user
//! names), the workspace's git state (commit and branch read from the
//! git directory, changed and untracked files through `git status` with a timeout; left
//! out when the workspace is not a repository) and the runtime's inputs
//! ([`qarig_runtimes::Runtime::fingerprint_inputs`]), each hashed after its secrets
//! were masked ([`qarig_runtimes::fingerprint`]): a file as its digest and size, a
//! directory as the sorted relative names of its files with their digests and sizes. When
//! the session reports what it loaded, [`complete`] adds the CLI version and the report,
//! and the node sends the parts with their digest
//! ([`qarig_protocol::node::SessionInfoEvent::fingerprint_of`]) in `session_info`.
//!
//! The parts hold labels, digests, sizes, counts and names, never file contents or the
//! user's paths.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use qarig_protocol::domain::RuntimeId;
use qarig_protocol::node::auth::AccountHmacKey;
use qarig_protocol::{Sha256Digest, canonical_json};
use qarig_runtimes::Redactor;
use qarig_runtimes::fingerprint::{FingerprintInput, InputFormat, content_digest, is_skipped_file};
use serde_json::{Map, Value, json};

mod repo;

/// How long each `git` command may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The most files hashed in one input directory; the entry is marked `incomplete` beyond.
const MAX_DIR_FILES: usize = 2000;

/// How deep an input directory is walked.
const MAX_DIR_DEPTH: usize = 8;

/// The most entries of one directory the parts list (the digest covers all of them).
const MAX_LISTED_ENTRIES: usize = 200;

/// Files larger than this are recorded by size only.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// What the node fingerprints for an attempt besides the agent's report.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    /// The runtime.
    pub runtime: RuntimeId,
    /// The agent executable the plan runs.
    pub executable: PathBuf,
    /// The repository of the attempt's working directory.
    pub place: Place,
    /// The runtime's inputs.
    pub inputs: Vec<FingerprintInput>,
    /// Known secret values, masked before anything is hashed.
    pub redactor: Redactor,
    /// The installation's key (`welcome.accountHmacKey`), for the executable path's HMAC;
    /// `None` before a hub of protocol 1.1 sent it, and the HMAC is left out.
    pub key: Option<AccountHmacKey>,
}

/// The parts that do not depend on the agent: hashing the inputs runs on a blocking
/// thread, the `git` commands with a timeout each.
pub(crate) async fn gather(source: Source) -> Map<String, Value> {
    let Source {
        runtime,
        executable,
        place,
        inputs,
        redactor,
        key,
    } = source;
    let hashed = tokio::task::spawn_blocking(move || {
        inputs
            .iter()
            .map(|input| hash_input(input, &redactor))
            .collect::<Vec<_>>()
    });
    let git = git_state(&place, true).await;
    let inputs = hashed.await.unwrap_or_default();
    let mut parts = Map::new();
    parts.insert("qarig".into(), json!(env!("CARGO_PKG_VERSION")));
    parts.insert(
        "os".into(),
        json!({ "platform": std::env::consts::OS, "arch": std::env::consts::ARCH }),
    );
    parts.insert("runtime".into(), json!(runtime.to_string()));
    // HMAC-SHA256 with the installation's key, computed like an account's HMAC: the same
    // on every node of the installation, and not reversed by trying user names.
    let mut cli = Map::new();
    if let Some(hmac) = key.and_then(|key| key.account_hmac(&executable.to_string_lossy()).ok()) {
        cli.insert("executablePathHmac".into(), json!(hmac));
    }
    parts.insert("cli".into(), Value::Object(cli));
    if let Some(git) = git {
        parts.insert("git".into(), git);
    }
    parts.insert("inputs".into(), Value::Array(inputs));
    parts
}

/// The full parts: `base` with the CLI version and the agent's report.
pub(crate) fn complete(
    base: &Map<String, Value>,
    cli_version: Option<&str>,
    report: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut parts = base.clone();
    if let (Some(version), Some(Value::Object(cli))) = (cli_version, parts.get_mut("cli")) {
        cli.insert("version".into(), json!(version));
    }
    if let Some(report) = report {
        parts.insert("report".into(), Value::Object(report.clone()));
    }
    parts
}

/// One input as the parts show it.
fn hash_input(input: &FingerprintInput, redactor: &Redactor) -> Value {
    let mut entry = Map::new();
    entry.insert("label".into(), json!(input.label));
    let skipped = input
        .path
        .file_name()
        .is_some_and(|name| is_skipped_file(&name.to_string_lossy()));
    if skipped {
        entry.insert("error".into(), json!("skipped"));
        return Value::Object(entry);
    }
    // The runtime's own path is followed if it is a link; links inside are not.
    match std::fs::metadata(&input.path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            entry.insert("missing".into(), json!(true));
        }
        Err(_) => {
            entry.insert("error".into(), json!("unreadable"));
        }
        Ok(meta) if meta.is_dir() => hash_dir(&input.path, redactor, &mut entry),
        Ok(meta) if meta.is_file() => {
            for (key, value) in hash_file(&input.path, meta.len(), input.format, redactor) {
                entry.insert(key, value);
            }
        }
        Ok(_) => {
            entry.insert("error".into(), json!("unsupported"));
        }
    }
    Value::Object(entry)
}

/// A file's `sha256` and `size`, or its `size` and an `error`.
fn hash_file(
    path: &Path,
    size: u64,
    format: InputFormat,
    redactor: &Redactor,
) -> Map<String, Value> {
    let mut entry = Map::new();
    entry.insert("size".into(), json!(size));
    if size > MAX_FILE_BYTES {
        entry.insert("error".into(), json!("too_large"));
        return entry;
    }
    match std::fs::read(path) {
        Ok(content) => match content_digest(format, &content, redactor) {
            Some(digest) => {
                entry.insert("sha256".into(), json!(digest.to_hex()));
            }
            None => {
                entry.insert("error".into(), json!("unparsable"));
            }
        },
        Err(_) => {
            entry.insert("error".into(), json!("unreadable"));
        }
    }
    entry
}

/// A directory: its files' relative names (with `/`, sorted) with their digests and sizes,
/// and a digest over all of them. Links are recorded by name, never followed; credential
/// and environment files are left out.
fn hash_dir(root: &Path, redactor: &Redactor, entry: &mut Map<String, Value>) {
    let mut files = Vec::new();
    let mut incomplete = false;
    walk(root, "", 0, redactor, &mut files, &mut incomplete);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let entries: Vec<Value> = files.into_iter().map(|(_, value)| value).collect();
    let digest = Sha256Digest::of(canonical_json(&Value::Array(entries.clone())));
    entry.insert("sha256".into(), json!(digest.to_hex()));
    entry.insert("files".into(), json!(entries.len()));
    if entries.len() > MAX_LISTED_ENTRIES {
        entry.insert(
            "entriesOmitted".into(),
            json!(entries.len() - MAX_LISTED_ENTRIES),
        );
    }
    entry.insert(
        "entries".into(),
        Value::Array(entries.into_iter().take(MAX_LISTED_ENTRIES).collect()),
    );
    if incomplete {
        entry.insert("incomplete".into(), json!(true));
    }
}

fn walk(
    dir: &Path,
    prefix: &str,
    depth: usize,
    redactor: &Redactor,
    files: &mut Vec<(String, Value)>,
    incomplete: &mut bool,
) {
    let Ok(read) = std::fs::read_dir(dir) else {
        *incomplete = true;
        return;
    };
    let mut children: Vec<_> = read.filter_map(Result::ok).collect();
    children.sort_by_key(std::fs::DirEntry::file_name);
    for child in children {
        if files.len() >= MAX_DIR_FILES {
            *incomplete = true;
            return;
        }
        let name = child.file_name().to_string_lossy().into_owned();
        if is_skipped_file(&name) {
            continue;
        }
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let Ok(meta) = std::fs::symlink_metadata(child.path()) else {
            *incomplete = true;
            continue;
        };
        if meta.file_type().is_symlink() {
            files.push((relative.clone(), json!({ "name": relative, "link": true })));
        } else if meta.is_dir() {
            if depth + 1 >= MAX_DIR_DEPTH {
                *incomplete = true;
            } else {
                walk(
                    &child.path(),
                    &relative,
                    depth + 1,
                    redactor,
                    files,
                    incomplete,
                );
            }
        } else if meta.is_file() {
            let format = InputFormat::for_file_name(&name);
            let mut value = hash_file(&child.path(), meta.len(), format, redactor);
            value.insert("name".into(), json!(relative));
            files.push((relative, Value::Object(value)));
        }
    }
}

/// The repository of a job's directory. It is settled while the job is prepared, before its
/// agent runs: what the agent makes of `.git` afterwards does not decide where the commit is
/// read (ADR 0025).
#[derive(Debug, Clone)]
pub(crate) struct Place {
    dir: PathBuf,
    repo: Option<repo::Repo>,
    worktree: bool,
}

impl Place {
    /// A directory of the machine's owner. An agent working in it may be able to change its
    /// repository's configuration.
    pub fn owners(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            repo: repo::find(dir),
            worktree: false,
        }
    }

    /// The worktree at `path`, made by the node and still one of the repository it was made
    /// from, whose git directory lies out of the agent's reach.
    pub fn worktree(path: &Path) -> Self {
        Self {
            worktree: true,
            ..Self::owners(path)
        }
    }

    /// A directory whose repository cannot be told.
    pub fn unknown(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            repo: None,
            worktree: false,
        }
    }

    /// Whether `git status` can run once an agent has worked here, without running commands
    /// the agent chose.
    pub fn is_worktree(&self) -> bool {
        self.worktree
    }
}

/// The git state of a job's directory: `commit` (absent before the first commit), `branch`
/// (absent when detached), read from the git directory without running git
/// ([`repo`]), and with `count` the `changed` and `untracked` file counts from `git status`,
/// left out when git is missing, fails or does not answer in time. `None` when the directory
/// is not in a repository.
///
/// `git status` runs with the repository's configuration, which can name commands for git to
/// run, as the node's user and outside any sandbox. In a worktree the node made, that is the
/// configuration of the registered repository, whatever the worktree's `.git` file or a
/// submodule says by now. Elsewhere it is what the directory holds: only for `count` before
/// the agent runs, or when the agent could run the commands itself (architecture §10). It runs
/// with `core.fsmonitor` and the untracked cache switched off and without optional locks, so
/// that it starts no file system monitor and writes nothing.
pub(crate) async fn git_state(place: &Place, count: bool) -> Option<Value> {
    let repo = place.repo.clone()?;
    let head = tokio::task::spawn_blocking({
        let repo = repo.clone();
        move || repo.head()
    })
    .await
    .ok()?;
    let mut git = Map::new();
    if let Some(commit) = head.commit {
        git.insert("commit".into(), json!(commit));
    }
    if let Some(branch) = head.branch {
        git.insert("branch".into(), json!(branch));
    }
    if count && let Some((changed, untracked)) = git_counts(place, &repo).await {
        git.insert("changed".into(), json!(changed));
        git.insert("untracked".into(), json!(untracked));
    }
    Some(Value::Object(git))
}

/// The numbers of changed and untracked files by `git status`; `None` when git is
/// missing, fails or does not answer in time, and in a worktree with submodules of its own:
/// looking into them would run git with their configuration.
async fn git_counts(place: &Place, repo: &repo::Repo) -> Option<(u64, u64)> {
    let mut command = tokio::process::Command::new("git");
    if place.worktree {
        if repo.git_dir.join("modules").exists() {
            return None;
        }
        // git does not take the verbatim form of Windows paths here.
        let plain = qarig_platform::paths::plain;
        command
            .arg("-C")
            .arg(plain(&repo.top))
            .arg("--git-dir")
            .arg(plain(&repo.git_dir))
            .arg("--work-tree")
            .arg(plain(&repo.top));
    } else {
        command.arg("-C").arg(&place.dir);
    }
    command.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        "--untracked-files=all",
        // Not into submodules: git would run there with their own configuration.
        "--ignore-submodules=dirty",
        "-z",
    ]);
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    hide_window(&mut command);
    let output = match tokio::time::timeout(GIT_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(_)) => return None,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "cannot run git for the fingerprint");
            return None;
        }
        Err(_) => {
            tracing::warn!("git status did not answer in time; the fingerprint has no file counts");
            return None;
        }
    };
    Some(parse_status(&String::from_utf8_lossy(&output.stdout)))
}

/// Counts the changed and untracked files in `git status --porcelain=v2 -z`.
fn parse_status(text: &str) -> (u64, u64) {
    let mut changed = 0u64;
    let mut untracked = 0u64;
    let mut records = text.split('\0').filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        match record.as_bytes().first() {
            Some(b'?') => untracked += 1,
            Some(b'#' | b'!') | None => {}
            Some(b'2') => {
                changed += 1;
                // A rename or copy: its original path follows as a record of its own.
                records.next();
            }
            Some(_) => changed += 1,
        }
    }
    (changed, untracked)
}

#[cfg(windows)]
fn hide_window(command: &mut tokio::process::Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut tokio::process::Command) {}

#[cfg(test)]
mod tests;
