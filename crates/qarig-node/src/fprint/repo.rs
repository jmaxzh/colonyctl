//! The commit and branch of the repository a workspace is in, read from its git directory
//! without running git (architecture §9.6): git started in a repository runs commands its
//! configuration names, such as `core.fsmonitor`, as the node's user.
//!
//! It reads what git itself would: `.git` in the directory or one of its ancestors,
//! either the git directory or a file `gitdir: <path>` naming it (worktrees,
//! submodules); `commondir` in a worktree's git directory, which names the directory
//! with the shared refs; `HEAD`, a symbolic ref (`ref: refs/heads/<branch>`) or a
//! detached commit; loose refs, then `packed-refs`. A repository that keeps its refs in
//! the reftable format has a `reftable` directory and no readable refs: commit and branch
//! are left out.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::report::names_another_machine;

/// The most bytes read from `HEAD`, a loose ref, `commondir` or a `.git` file.
const MAX_SMALL_FILE: u64 = 64 * 1024;

/// How many symbolic refs are followed from `HEAD`.
const MAX_SYMREF_DEPTH: usize = 5;

/// A repository found from a workspace directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Repo {
    /// The top directory of its work tree.
    pub(super) top: PathBuf,
    /// The git directory: `HEAD` and per-worktree refs.
    pub(super) git_dir: PathBuf,
    /// The directory with the shared refs and `packed-refs` (the git directory itself,
    /// except in a worktree).
    common_dir: PathBuf,
}

/// What `HEAD` names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Head {
    /// The commit (hex), absent before the first commit or when the refs cannot be read.
    pub commit: Option<String>,
    /// The branch, absent when `HEAD` is detached.
    pub branch: Option<String>,
}

/// The repository `dir` is in: the nearest `.git` of `dir` and its ancestors. `None` when
/// there is none, or when the nearest is neither a git directory nor a `gitdir:` file
/// naming one (git refuses such a workspace too). A file that leads from this machine to
/// another one is not followed: Windows would log in there.
pub(super) fn find(dir: &Path) -> Option<Repo> {
    let dot_git = dir
        .ancestors()
        .map(|ancestor| ancestor.join(".git"))
        .find(|candidate| candidate.exists())?;
    let top = dot_git.parent()?.to_path_buf();
    let away = |path: &Path| names_another_machine(path) && !names_another_machine(dir);
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = read_small(&dot_git)?;
        let target = text.trim_end().strip_prefix("gitdir:")?.trim();
        if target.is_empty() {
            return None;
        }
        top.join(target)
    };
    if away(&git_dir) || !git_dir.join("HEAD").is_file() {
        return None;
    }
    let common_dir = match read_small(&git_dir.join("commondir")) {
        Some(text) if !text.trim().is_empty() => git_dir.join(text.trim()),
        _ => git_dir.clone(),
    };
    if away(&common_dir) {
        return None;
    }
    Some(Repo {
        top,
        git_dir,
        common_dir,
    })
}

impl Repo {
    /// What `HEAD` names: its branch and the commit it resolves to.
    pub(super) fn head(&self) -> Head {
        if self.common_dir.join("reftable").is_dir() {
            return Head::default();
        }
        let Some(text) = read_small(&self.git_dir.join("HEAD")) else {
            return Head::default();
        };
        let text = text.trim();
        match text.strip_prefix("ref:") {
            Some(name) => {
                let name = name.trim();
                Head {
                    commit: self.resolve(name, 0),
                    branch: name
                        .strip_prefix("refs/heads/")
                        .filter(|branch| !branch.is_empty())
                        .map(str::to_owned),
                }
            }
            None => Head {
                commit: object_id(text),
                branch: None,
            },
        }
    }

    /// The commit a ref resolves to, following symbolic refs: its loose file (in the git
    /// directory, then in the common directory), else its line in `packed-refs`.
    fn resolve(&self, name: &str, depth: usize) -> Option<String> {
        if depth > MAX_SYMREF_DEPTH || !plain_ref_name(name) {
            return None;
        }
        let mut bases = vec![&self.git_dir];
        if self.common_dir != self.git_dir {
            bases.push(&self.common_dir);
        }
        for base in bases {
            let path = name
                .split('/')
                .fold(base.clone(), |path, part| path.join(part));
            if !path.is_file() {
                continue;
            }
            let text = read_small(&path)?;
            let text = text.trim();
            return match text.strip_prefix("ref:") {
                Some(target) => self.resolve(target.trim(), depth + 1),
                None => object_id(text),
            };
        }
        self.packed(name)
    }

    /// The commit of `name` in `packed-refs`.
    fn packed(&self, name: &str) -> Option<String> {
        let file = std::fs::File::open(self.common_dir.join("packed-refs")).ok()?;
        for line in BufReader::new(file).lines() {
            let line = line.ok()?;
            if line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((id, ref_name)) = line.split_once(' ')
                && ref_name.trim_end() == name
            {
                return object_id(id);
            }
        }
        None
    }
}

/// Whether `name` is a ref name that stays inside the git directory: below `refs/`, made
/// of non-empty components other than `.` and `..`, without `\` or `:`.
fn plain_ref_name(name: &str) -> bool {
    name.starts_with("refs/")
        && !name.contains(['\\', ':'])
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A commit id: 40 (SHA-1) or 64 (SHA-256) hex digits, lowercased.
fn object_id(text: &str) -> Option<String> {
    let text = text.trim();
    (matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

/// A small text file, at most [`MAX_SMALL_FILE`] bytes of it.
fn read_small(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_SMALL_FILE).read_to_string(&mut text).ok()?;
    Some(text)
}
