//! Code and files of the dispatching machine that go along with a job (ADR 0029): fetched from
//! the hub's blob endpoint while the attempt is prepared, checked, and put into the job's own
//! worktree. Files land in its `.qarig/files/`, which git ignores; code is a git bundle the
//! repository fetches from ([`crate::repos::fetch_local`]).
//!
//! An earlier job may have used the worktree, and its agent may have put links in place of
//! directories there. The node, which no sandbox holds back, writes only through directories it
//! checked ([`own_dir`]) and replaces what is in the way without following it.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use qarig_platform::paths::portable_name_problem;
use qarig_protocol::Sha256Digest;
use qarig_protocol::domain::JobFile;
use qarig_protocol::ids::LeaseEpoch;
use qarig_protocol::node::{CodeBundle, RejectReason, StartJob};

use crate::blob::{DownloadError, digest_file};
use crate::bundle::{self, BundleError};
use crate::context::Context;
use crate::policy::Rejection;
use crate::worktree::remove_tree;

/// The directory of qarig's in a worktree it made for a job; git ignores what is in it.
pub(crate) const WORKTREE_DIR_NAME: &str = ".qarig";

/// Where files that go along with a job lie in it.
const FILES_DIR_NAME: &str = "files";

/// Where they are while they arrive.
const INCOMING_DIR_NAME: &str = "incoming";

/// What the `.gitignore` in [`WORKTREE_DIR_NAME`] says.
const IGNORE_ALL: &str = "*\n";

/// `name` in `parent` as a directory that is really there: made if there is none, an error if
/// something else, such as a link, has its name.
fn real_dir(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let dir = parent.join(name);
    match std::fs::create_dir(&dir) {
        Ok(()) => return Ok(dir),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if dir.symlink_metadata()?.is_dir() {
        return Ok(dir);
    }
    Err(io::Error::other(format!(
        "`{}` was replaced by something that is not a directory",
        dir.display()
    )))
}

/// The directory `path` in qarig's own directory of a job's worktree. No program of an earlier
/// job may run there any more.
pub(crate) fn own_dir(worktree: &Path, path: &[&str]) -> io::Result<PathBuf> {
    let own = real_dir(worktree, WORKTREE_DIR_NAME)?;
    let ignore = own.join(".gitignore");
    let is_ours = ignore
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() == IGNORE_ALL.len() as u64)
        && std::fs::read(&ignore).is_ok_and(|text| text == IGNORE_ALL.as_bytes());
    if !is_ours {
        match std::fs::remove_file(&ignore) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&ignore)
            .and_then(|mut file| io::Write::write_all(&mut file, IGNORE_ALL.as_bytes()))?;
    }
    path.iter().try_fold(own, |dir, name| real_dir(&dir, name))
}

/// Deletes whatever is at `path`, without following a link.
async fn clear(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => remove_tree(path, Duration::from_secs(1)).await,
        // On Windows a link to a directory is removed as one.
        Ok(_) => std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn rejection(what: &str, error: &BundleError) -> Rejection {
    let detail = match error {
        BundleError::Fetch(DownloadError::Refused {
            status: 404 | 410, ..
        }) => format!("{what}: the hub does not have it any more: dispatch the job again"),
        BundleError::Fetch(e) => format!("{what}: cannot be fetched from the hub: {e}"),
        other => format!("{what}: {other}"),
    };
    Rejection::new(error.reject_reason(), detail)
}

/// Refuses what would not fit on the disk of `dir`.
fn check_room(ctx: &Context, dir: &Path, bytes: u64) -> Result<(), Rejection> {
    let wanted = bytes.saturating_add(ctx.config.node.min_free_disk_bytes);
    match qarig_platform::free_disk_bytes(dir) {
        Ok(free) if free < wanted => Err(Rejection::new(
            RejectReason::DiskFull,
            format!(
                "what goes along with the job needs {bytes} bytes, and the disk of `{}` has \
                 {free} left",
                dir.display()
            ),
        )),
        _ => Ok(()),
    }
}

/// Fetches a file from the hub to `dest` and checks it.
async fn fetch(
    ctx: &Context,
    sha256: Sha256Digest,
    size: u64,
    dest: &Path,
) -> Result<(), BundleError> {
    ctx.blobs.download_large(&sha256, size, dest).await?;
    if digest_file(dest).await? == (sha256, size) {
        return Ok(());
    }
    Err(BundleError::Invalid(
        "the bytes the hub sent do not match the digest".to_owned(),
    ))
}

/// The fetched bundle of a job's code, removed when dropped.
#[derive(Debug)]
pub(crate) struct Code {
    /// What it holds.
    pub spec: CodeBundle,
    /// Where it lies.
    pub path: PathBuf,
}

impl Drop for Code {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Fetches the code of a job into the node's data directory.
pub(crate) async fn fetch_code(
    ctx: &Context,
    epoch: LeaseEpoch,
    spec: &CodeBundle,
) -> Result<Code, Rejection> {
    let what = "the code sent along with the job";
    let failed = |e: io::Error| rejection(what, &BundleError::Io(e));
    check_room(ctx, &ctx.data_dir, spec.bundle.size)?;
    let dir = ctx.data_dir.join(INCOMING_DIR_NAME);
    std::fs::create_dir_all(&dir).map_err(failed)?;
    // Removed also when this is given up.
    let code = Code {
        spec: spec.clone(),
        path: dir.join(format!("{}.bundle", epoch.get())),
    };
    fetch(ctx, spec.bundle.sha256, spec.bundle.size, &code.path)
        .await
        .map_err(|e| rejection(what, &e))?;
    Ok(code)
}

/// Removes what an earlier run of the node had not finished with. Called before anything is
/// prepared.
pub(crate) fn forget_incoming(node_dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(node_dir.join(INCOMING_DIR_NAME)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Puts the files that go along with a job into its worktree; returns the directory they are
/// in. One with the name of a file of an earlier job there replaces it.
pub(crate) async fn bring(
    ctx: &Context,
    command: &StartJob,
    worktree: &Path,
) -> Result<Option<PathBuf>, Rejection> {
    if command.files.is_empty() {
        return Ok(None);
    }
    let refuse = |detail: String| Rejection::new(RejectReason::InvalidRequest, detail);
    for file in &command.files {
        let problem = if file.name.eq_ignore_ascii_case(".git") {
            Some("names a repository")
        } else {
            portable_name_problem(&file.name)
        };
        if let Some(why) = problem {
            return Err(refuse(format!(
                "`{}` is not a usable file name: it {why}",
                file.name.escape_debug()
            )));
        }
    }
    // A directory is there twice while it is unpacked.
    let bytes = command
        .files
        .iter()
        .map(|file| file.size.saturating_mul(1 + u64::from(file.directory)))
        .fold(0, u64::saturating_add);
    check_room(ctx, worktree, bytes)?;
    let unavailable = |e: io::Error| {
        rejection(
            &format!("`{}`", worktree.join(WORKTREE_DIR_NAME).display()),
            &BundleError::Io(e),
        )
    };
    let own = own_dir(worktree, &[]).map_err(unavailable)?;
    // Left by a job that was stopped here.
    clear(&own.join(INCOMING_DIR_NAME))
        .await
        .map_err(unavailable)?;
    let incoming = real_dir(&own, INCOMING_DIR_NAME).map_err(unavailable)?;
    let files = real_dir(&own, FILES_DIR_NAME).map_err(unavailable)?;
    for file in &command.files {
        bring_one(ctx, file, &incoming, &files)
            .await
            .map_err(|e| rejection(&format!("`{}`", file.name), &e))?;
    }
    clear(&incoming).await.map_err(unavailable)?;
    Ok(Some(files))
}

async fn bring_one(
    ctx: &Context,
    file: &JobFile,
    incoming: &Path,
    files: &Path,
) -> Result<(), BundleError> {
    let arrived = incoming.join(file.sha256.to_hex());
    let dest = files.join(&file.name);
    let units = dest.as_os_str().to_string_lossy().encode_utf16().count();
    if bundle::MAX_PATH_UNITS.is_some_and(|max| units > max) {
        return Err(BundleError::Invalid(format!(
            "`{}` is longer than programs accept without Windows long path support",
            dest.display()
        )));
    }
    fetch(ctx, file.sha256, file.size, &arrived).await?;
    clear(&dest).await?;
    if file.directory {
        return tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&arrived)?;
            bundle::unpack(&bytes, &dest, bundle::MAX_PATH_UNITS, false)?;
            Ok(std::fs::remove_file(&arrived)?)
        })
        .await
        .unwrap_or_else(|e| Err(BundleError::Invalid(format!("unpacking failed: {e}"))));
    }
    std::fs::rename(&arrived, &dest)?;
    if file.executable {
        bundle::make_executable(&dest)?;
    }
    Ok(())
}

/// What the agent is told of the code and the files that came along.
pub(crate) fn instructions(command: &StartJob, files: Option<&Path>) -> String {
    let mut text = String::new();
    if let Some(code) = &command.code {
        text.push_str(&format!(
            "\n\n---\nThe code checked out is the working copy of whoever gave you this job, commit {}",
            code.commit
        ));
        if code.commit == code.base {
            text.push_str(". It may not be pushed.\n");
        } else {
            text.push_str(&format!(
                ". It is not pushed: `git diff {} HEAD` shows the changes that were not committed there.\n",
                code.base
            ));
        }
    }
    if let Some(dir) = files {
        text.push_str(&format!(
            "\n\n---\nThese files came along with the job, in `{}`:\n\n",
            dir.display()
        ));
        for file in &command.files {
            let kind = if file.directory { " (a directory)" } else { "" };
            text.push_str(&format!("- `{}`{kind}\n", file.name));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn link(target: &Path, at: &Path) {
        std::os::unix::fs::symlink(target, at).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn qarigs_directory_is_made_once_and_ignored() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for _ in 0..2 {
            let made = own_dir(dir.path(), &["evidence", "7"])?;
            assert_eq!(made, dir.path().join(".qarig").join("evidence").join("7"));
            assert!(made.is_dir());
        }
        let ignore = dir.path().join(".qarig").join(".gitignore");
        assert_eq!(std::fs::read_to_string(&ignore)?, "*\n");
        std::fs::write(&ignore, "")?;
        own_dir(dir.path(), &[])?;
        assert_eq!(std::fs::read_to_string(&ignore)?, "*\n");
        Ok(())
    }

    #[test]
    fn a_file_in_place_of_a_directory_is_refused() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join(".qarig"), "x")?;
        assert!(own_dir(dir.path(), &[]).is_err());
        Ok(())
    }

    /// What an earlier agent left there does not lead the node out of the worktree.
    #[cfg(unix)]
    #[tokio::test]
    async fn links_are_not_followed() -> io::Result<()> {
        let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let victim = outside.path().join("victim");
        std::fs::write(&victim, "mine")?;
        link(outside.path(), &dir.path().join(".qarig"));
        assert!(own_dir(dir.path(), &[]).is_err());
        std::fs::remove_file(dir.path().join(".qarig"))?;

        std::fs::create_dir(dir.path().join(".qarig"))?;
        link(&victim, &dir.path().join(".qarig").join(".gitignore"));
        link(outside.path(), &dir.path().join(".qarig").join("files"));
        assert!(own_dir(dir.path(), &["files"]).is_err());
        clear(&dir.path().join(".qarig").join("files")).await?;
        own_dir(dir.path(), &["files"])?;
        assert_eq!(std::fs::read_to_string(&victim)?, "mine");
        Ok(())
    }
}
