//! Worktrees for jobs: their records, creating one, and removing one no agent ever used
//! (ADR 0025).
//!
//! A worktree is recorded in `node.db` before anything of it exists, with every git process
//! that works for it. So nothing qarig created is forgotten, and a directory without a
//! record is never touched. Whether an agent used it is decided by the launch record alone
//! (`launches.accepted_at_ms`, ADR 0015): one whose attempt was never accepted holds nothing
//! of value and is removed by force, any other one only under the conditions of
//! [`crate::cleanup`].

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use qarig_platform::{ProcessIdentity, RecordedLaunch, RecordedTree, paths};
use qarig_protocol::ids::{LeaseEpoch, RepoName};
use qarig_protocol::node::{RejectReason, StartJob};
use rusqlite::{OptionalExtension, Row as SqlRow, params};

use tokio::sync::OwnedMutexGuard;

use crate::cleanup;
use crate::context::Context;
use crate::db::DbError;
use crate::files::Code;
use crate::policy::{self, Rejection};
use crate::repos::{self, Git, GitCommand, GitError, GitOwner, PathLocks, temporary};
use crate::store::{Store, epoch_i64, now_ms};

/// How long fetching the repository and creating the worktree may take together, counted
/// from when the attempt holds the repository's lock.
const CREATE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How long the node waits for a recorded git process tree to end.
const GIT_KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an unused directory is tried to be deleted at once: processes that were just
/// ended may still hold files in it.
const DISCARD_PATIENCE: Duration = Duration::from_secs(10);

/// How long git may take for a small change to its own records.
pub(crate) const RECORD_TIMEOUT: Duration = Duration::from_secs(60);

/// The file in a worktree root that shows it is the one worktrees were created in, and not the
/// empty directory a disk is mounted at.
pub(crate) const ROOT_MARKER: &str = ".qarig-worktrees";

/// Whether the root of the worktree at `path` is there. Only then is a missing worktree gone.
pub(crate) fn root_is_there(path: &Path) -> bool {
    path.parent()
        .is_some_and(|root| root.join(ROOT_MARKER).is_file())
}

/// Marks `root` when it is used for the first time. A root without the mark although
/// worktrees are recorded there is refused: its disk is most likely away.
fn claim_root(store: &Store, root: &Path) -> Result<(), Rejection> {
    let marker = root.join(ROOT_MARKER);
    if marker.is_file() {
        return Ok(());
    }
    let recorded =
        all(store).map_err(|e| temporary(format!("the recorded worktrees cannot be read: {e}")))?;
    let used = recorded
        .iter()
        .filter_map(|worktree| worktree.path.parent())
        .any(|parent| paths::is_within(parent, root) && paths::is_within(root, parent));
    if used {
        return Err(temporary(format!(
            "worktrees are recorded in `{}`, but its file `{ROOT_MARKER}` is missing: the disk may \
             not be mounted. If they are really gone, create an empty file of that name there",
            root.display()
        )));
    }
    std::fs::write(
        &marker,
        "qarig creates worktrees for jobs here. While this file is missing, it takes them to\n\
         be on a disk that is not mounted.\n",
    )
    .map_err(|e| {
        Rejection::new(
            RejectReason::WorkspaceUnavailable,
            format!("`{}` cannot be written: {e}", marker.display()),
        )
    })
}

/// What the node needs to create, use and remove worktrees.
#[derive(Debug)]
pub(crate) struct Worktrees {
    /// Runs git.
    pub git: Git,
    /// Where they are created (`[node] worktree_root`, or `worktrees/` in the node's data
    /// directory).
    pub root: PathBuf,
    /// One lock per repository: fetching and creating run one at a time.
    repos: PathLocks,
    /// One lock per worktree and per job directory: held while it is created, handed to a
    /// job, checked and removed.
    pub dirs: PathLocks,
}

impl Worktrees {
    pub fn new(root: PathBuf, git: Git) -> Self {
        Self {
            git,
            root,
            repos: PathLocks::default(),
            dirs: PathLocks::default(),
        }
    }
}

/// Where a recorded worktree is in its life (`worktrees.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// Being created: what is there after a crash is unfinished.
    Creating,
    /// Checked out.
    Ready,
    /// Being deleted: after a crash the deletion goes on.
    Removing,
}

/// A row of `worktrees`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktree {
    pub path: PathBuf,
    pub repo: RepoName,
    pub epoch: LeaseEpoch,
    pub state: State,
    git: Option<ProcessIdentity>,
    boot_id: Option<String>,
    /// Whether its attempt was accepted, so an agent may have worked in it.
    pub used: bool,
}

const SELECT: &str =
    "SELECT w.path, w.repo, w.lease_epoch, w.state, w.git_pid, w.git_start_time, w.boot_id,
        EXISTS (SELECT 1 FROM launches l
                 WHERE l.lease_epoch = w.lease_epoch AND l.accepted_at_ms IS NOT NULL)
   FROM worktrees w";

fn from_row(row: &SqlRow<'_>) -> rusqlite::Result<Worktree> {
    let state: String = row.get(3)?;
    let pid: Option<u32> = row.get(4)?;
    let start_time: Option<i64> = row.get(5)?;
    Ok(Worktree {
        path: PathBuf::from(row.get::<_, String>(0)?),
        repo: RepoName::new(row.get::<_, String>(1)?),
        epoch: LeaseEpoch::new(u64::try_from(row.get::<_, i64>(2)?).unwrap_or_default()),
        state: match state.as_str() {
            "ready" => State::Ready,
            "removing" => State::Removing,
            _ => State::Creating,
        },
        git: pid.zip(start_time).map(|(pid, start)| ProcessIdentity {
            pid,
            start_time: u64::try_from(start).unwrap_or_default(),
        }),
        boot_id: row.get(6)?,
        used: row.get(7)?,
    })
}

/// Every recorded worktree, oldest first.
pub(crate) fn all(store: &Store) -> Result<Vec<Worktree>, DbError> {
    store.with_conn(|conn| {
        conn.prepare(&format!("{SELECT} ORDER BY w.lease_epoch"))?
            .query_map([], from_row)?
            .collect()
    })
}

/// The worktree created for the attempt with lease epoch `epoch`.
pub(crate) fn of_epoch(store: &Store, epoch: LeaseEpoch) -> Result<Option<Worktree>, DbError> {
    store.with_conn(|conn| {
        conn.query_row(
            &format!("{SELECT} WHERE w.lease_epoch = ?1"),
            [epoch_i64(epoch)],
            from_row,
        )
        .optional()
    })
}

/// Deletes the refs that keep the local code checked out in a worktree that is gone, then its
/// record, which stays when the refs do: they are found by it.
pub(crate) async fn forget(ctx: &Context, worktree: &Worktree) -> Result<(), String> {
    if let Some(repo) = ctx.config.repos.get(&worktree.repo) {
        if !repo.path.is_dir() {
            return Err(format!(
                "its repository `{}` is not there: its disk may not be mounted",
                repo.path.display()
            ));
        }
        let refs = repos::local_refs(&worktree.path, worktree.epoch);
        repos::forget_local(&ctx.worktrees.git, &repo.path, &refs)
            .await
            .map_err(|e| format!("the refs of its code cannot be deleted: {e}"))?;
    }
    ctx.store
        .with_conn(|conn| {
            conn.execute(
                "DELETE FROM worktrees WHERE lease_epoch = ?1",
                [epoch_i64(worktree.epoch)],
            )
        })
        .map_err(|e| format!("its record cannot be deleted: {e}"))?;
    Ok(())
}

/// The version of the repository a job tests.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Version<'a> {
    /// The remote's default branch; in a worktree that is there already, what is checked out.
    Default,
    /// A branch of the remote, a tag or a commit.
    Ref(&'a str),
    /// The code that came along with the job.
    Local(&'a Code),
}

impl<'a> Version<'a> {
    pub fn new(git_ref: Option<&'a str>, code: Option<&'a Code>) -> Self {
        match (code, git_ref) {
            (Some(code), _) => Self::Local(code),
            (None, Some(git_ref)) => Self::Ref(git_ref),
            (None, None) => Self::Default,
        }
    }

    /// Gets the version into the registered checkout and returns its commit. `refs` is where
    /// the worktree at `path`, made for `epoch`, keeps local code; `attempt` asks for it.
    async fn fetch(
        self,
        git: &Git,
        repo: &RepoName,
        checkout: &Path,
        (path, epoch): (&Path, LeaseEpoch),
        attempt: LeaseEpoch,
        owner: &GitOwner<'_>,
    ) -> Result<String, Rejection> {
        match self {
            Self::Default => repos::fetch(git, repo, checkout, None, owner).await,
            Self::Ref(git_ref) => repos::fetch(git, repo, checkout, Some(git_ref), owner).await,
            Self::Local(code) => {
                let refs = repos::local_refs(path, epoch);
                repos::fetch_local(git, repo, checkout, code, &refs, attempt, owner).await
            }
        }
    }
}

impl std::fmt::Display for Version<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Default => f.write_str("the default branch"),
            Self::Ref(git_ref) => write!(f, "`{git_ref}`"),
            Self::Local(_) => f.write_str("the code sent along"),
        }
    }
}

/// The recorded worktree `dir` lies in, if any. `dir` must be resolved
/// ([`paths::resolve`]).
pub(crate) fn containing(store: &Store, dir: &Path) -> Result<Option<Worktree>, DbError> {
    Ok(all(store)?.into_iter().find(|worktree| {
        paths::resolve(&worktree.path).is_ok_and(|path| paths::is_within(dir, &path))
    }))
}

/// A created worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Created {
    /// Its directory, in the form programs get as their working directory.
    pub path: PathBuf,
    /// The full id of the commit checked out.
    pub commit: String,
}

/// Creates the worktree of an attempt: fetches `version` and checks it out detached in `<root>/<repo>-<job>-<lease epoch>`.
/// `note_dir` learns the directory before anything exists there.
///
/// On an error, and when the future is dropped, what exists by then stays, with its record:
/// the caller ends git and removes it with [`discard_unused`].
pub(crate) async fn create(
    ctx: &Context,
    command: &StartJob,
    repo: &RepoName,
    version: Version<'_>,
    note_dir: impl Fn(&Path),
) -> Result<Created, Rejection> {
    let trees = &ctx.worktrees;
    let checkout = repos::registered(&ctx.config, repo)?;
    let lasting = |detail: String| Rejection::new(RejectReason::WorkspaceUnavailable, detail);
    std::fs::create_dir_all(&trees.root).map_err(|e| {
        lasting(format!(
            "the worktree root `{}` cannot be created: {e}",
            trees.root.display()
        ))
    })?;
    let root = paths::resolve(&trees.root)
        .map_err(|e| lasting(format!("the worktree root `{}`: {e}", trees.root.display())))?;
    let dir_name = format!("{repo}-{}-{}", command.job.get(), command.lease_epoch.get());
    let resolved = root.join(&dir_name);
    policy::check_worktree_place(&ctx.data_dir, &resolved)?;
    claim_root(&ctx.store, &paths::plain(&root))?;
    let path = policy::working_dir_for_programs(&resolved).ok_or_else(|| {
        lasting(format!(
            "worktree `{}`: its path is too long or has no plain form; set a shorter `[node] \
             worktree_root`",
            resolved.display()
        ))
    })?;
    let _using = trees.dirs.lock(&path).await;
    note_dir(&path);

    // What an earlier run of the node left of this attempt.
    if !discard_locked(ctx, command.lease_epoch).await {
        return Err(temporary(format!(
            "worktree `{}`: an earlier try to create it could not be removed yet",
            path.display()
        )));
    }
    if path.symlink_metadata().is_ok() {
        return Err(lasting(format!(
            "`{}` exists, and this node did not create it",
            path.display()
        )));
    }
    let _creating = trees
        .repos
        .lock(&paths::resolve(&checkout).unwrap_or_else(|_| checkout.clone()))
        .await;
    match tokio::time::timeout(
        CREATE_TIMEOUT,
        create_locked(ctx, command, repo, &checkout, version, &path),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(temporary(format!(
            "repository `{repo}`: fetching and creating the worktree took longer than {} minutes",
            CREATE_TIMEOUT.as_secs() / 60
        ))),
    }
}

/// Checks out `version`, detached, in a worktree an earlier job used, and returns the commit
/// checked out; with [`Version::Default`] everything stays as it is. `using` is the worktree's lock. Refused
/// while files git knows are changed: they are somebody's work ([`cleanup::check_switch`]).
///
/// A checkout that began is carried through, also when the future is dropped: one broken off
/// would leave a worktree that looks changed.
pub(crate) async fn switch(
    ctx: &Arc<Context>,
    command: &StartJob,
    worktree: &Worktree,
    using: OwnedMutexGuard<()>,
    version: Version<'_>,
) -> Result<String, Rejection> {
    let path = worktree.path.clone();
    let lasting = |detail: String| {
        let detail = format!("worktree `{}`: {detail}", path.display());
        Rejection::new(RejectReason::WorkspaceUnavailable, detail)
    };
    if matches!(version, Version::Default) {
        let checked = cleanup::check_own(ctx, worktree).await;
        checked.map_err(lasting)?;
        return head(ctx, &path).await;
    }
    let checked = cleanup::check_switch(ctx, worktree).await;
    checked.map_err(|why| lasting(format!("{version} is not checked out: {why}")))?;
    let checkout = repos::registered(&ctx.config, &worktree.repo)?;
    let marker = ctx.store.marker(command.lease_epoch);
    let repo = ctx
        .worktrees
        .repos
        .lock(&paths::resolve(&checkout).unwrap_or_else(|_| checkout.clone()))
        .await;
    let owner = GitOwner {
        marker: &marker,
        on_spawn: &|_| {},
    };
    let git = &ctx.worktrees.git;
    let place = (worktree.path.as_path(), worktree.epoch);
    let attempt = command.lease_epoch;
    let fetch = version.fetch(git, &worktree.repo, &checkout, place, attempt, &owner);
    let commit = tokio::time::timeout(CREATE_TIMEOUT, fetch)
        .await
        .map_err(|_| {
            temporary(format!(
                "repository `{}`: fetching took longer than {} minutes",
                worktree.repo,
                CREATE_TIMEOUT.as_secs() / 60
            ))
        })??;
    drop(repo);
    let ctx = Arc::clone(ctx);
    let switching = tokio::spawn(async move {
        let _using = using;
        let owner = GitOwner {
            marker: &marker,
            on_spawn: &|_| {},
        };
        let checkout = GitCommand::new(
            &path,
            // An ignored file may be the only copy of something.
            ["checkout", "--quiet", "--detach", "--no-overwrite-ignore"],
        )
        .arg(&commit)
        .arg("--")
        .timeout(CREATE_TIMEOUT)
        .for_attempt(&owner);
        match ctx.worktrees.git.run(checkout).await {
            Ok(_) => head(&ctx, &path).await,
            Err(e) => {
                let detail = format!(
                    "worktree `{}`: cannot check out the commit: {e}",
                    path.display()
                );
                Err(
                    if ctx.disk_low(&ctx.worktrees.root) || add_may_work_later(&e) {
                        temporary(detail)
                    } else {
                        Rejection::new(RejectReason::WorkspaceUnavailable, detail)
                    },
                )
            }
        }
    });
    switching
        .await
        .unwrap_or_else(|e| Err(temporary(format!("the checkout was broken off: {e}"))))
}

/// The commit checked out in a worktree whose owner was checked.
async fn head(ctx: &Context, path: &Path) -> Result<String, Rejection> {
    let head = GitCommand::new(path, ["rev-parse", "HEAD"]);
    let head = ctx.worktrees.git.run(head).await.map_err(|e| {
        let detail = format!("worktree `{}`: cannot read its commit: {e}", path.display());
        Rejection::new(RejectReason::WorkspaceUnavailable, detail)
    })?;
    Ok(head.trim().to_owned())
}

async fn create_locked(
    ctx: &Context,
    command: &StartJob,
    repo: &RepoName,
    checkout: &Path,
    version: Version<'_>,
    path: &Path,
) -> Result<Created, Rejection> {
    let trees = &ctx.worktrees;
    let epoch = command.lease_epoch;
    let disk_full = || {
        Rejection::new(
            RejectReason::DiskFull,
            "the disk of the worktree root is below its free-space watermark",
        )
    };
    // Checked now: another attempt may have filled it while this one waited.
    if ctx.disk_low(&trees.root) {
        return Err(disk_full());
    }
    let not_recorded = |e: DbError| temporary(format!("the worktree cannot be recorded: {e}"));
    let boot = ctx.store.boot_id().as_str().to_owned();
    ctx.store
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO worktrees (path, repo, lease_epoch, boot_id, state, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'creating', ?5)",
                params![
                    path.to_string_lossy(),
                    repo.as_str(),
                    epoch_i64(epoch),
                    boot,
                    now_ms()
                ],
            )
        })
        .map_err(not_recorded)?;
    // The attempt's own marker, which its agent gets later.
    let marker = ctx.store.marker(epoch);
    let on_spawn = |process: ProcessIdentity| {
        let recorded = ctx.store.with_conn(|conn| {
            conn.execute(
                "UPDATE worktrees SET git_pid = ?1, git_start_time = ?2 WHERE lease_epoch = ?3",
                params![
                    process.pid,
                    i64::try_from(process.start_time).unwrap_or(i64::MAX),
                    epoch_i64(epoch)
                ],
            )
        });
        if let Err(e) = recorded {
            tracing::error!(error = %e, "cannot record the git process");
        }
    };
    let owner = GitOwner {
        marker: &marker,
        on_spawn: &on_spawn,
    };
    let commit = version
        .fetch(&trees.git, repo, checkout, (path, epoch), epoch, &owner)
        .await?;
    // Created here, not by git: a directory someone else made meanwhile is an error, and
    // git accepts an empty one.
    if let Err(e) = std::fs::create_dir(path) {
        if e.kind() == io::ErrorKind::AlreadyExists {
            // Not qarig's: without a record it is never touched.
            if let Ok(Some(row)) = of_epoch(&ctx.store, epoch) {
                forget(ctx, &row).await.map_err(temporary)?;
            }
        }
        return Err(Rejection::new(
            RejectReason::WorkspaceUnavailable,
            format!("worktree `{}` cannot be created: {e}", path.display()),
        ));
    }
    let add = GitCommand::new(
        checkout,
        ["worktree", "add", "--quiet", "--detach", "--end-of-options"],
    )
    .arg(path)
    .arg(&commit)
    // Cleaning up reads what was checked out here from the worktree's reflog.
    .setting("core.logAllRefUpdates=true")
    .for_attempt(&owner);
    if let Err(e) = trees.git.run(add).await {
        if ctx.disk_low(&trees.root) {
            return Err(disk_full());
        }
        let detail = format!("repository `{repo}`: cannot create the worktree: {e}");
        return Err(if add_may_work_later(&e) {
            temporary(detail)
        } else {
            Rejection::new(RejectReason::WorkspaceUnavailable, detail)
        });
    }
    ctx.store
        .with_conn(|conn| {
            conn.execute(
                "UPDATE worktrees SET state = 'ready', git_commit = ?1, ready_at_ms = ?2,
                        git_pid = NULL, git_start_time = NULL
                  WHERE lease_epoch = ?3",
                params![commit, now_ms(), epoch_i64(epoch)],
            )
        })
        .map_err(not_recorded)?;
    tracing::info!(path = %path.display(), %commit, "worktree created");
    Ok(Created {
        path: path.to_path_buf(),
        commit,
    })
}

/// Whether a failed `git worktree add` may succeed at another time: a filter that downloads
/// files (Git LFS), missing objects of a partial clone, or another git at work.
fn add_may_work_later(error: &GitError) -> bool {
    let GitError::Failed(text) = error else {
        return !matches!(error, GitError::Spawn(_));
    };
    ["filter", "promisor", "unable to access", ".lock"]
        .iter()
        .any(|sign| text.contains(sign))
}

/// Ends the git processes recorded for worktrees that were never used: an earlier run of
/// the node program may have left them running (on Unix; on Windows they end with it).
/// Called when the node starts, before anything is prepared.
pub(crate) async fn end_recorded_git(store: &Store) {
    match all(store) {
        Ok(rows) => {
            for row in rows.iter().filter(|row| !row.used) {
                end_git(store, row).await;
            }
        }
        Err(e) => tracing::error!(error = %e, "cannot read the recorded worktrees"),
    }
}

/// Ends the recorded git process tree; `false` when something of it may still run.
async fn end_git(store: &Store, worktree: &Worktree) -> bool {
    let boot = store.boot_id().as_str();
    let recorded = RecordedLaunch {
        root: worktree.git.filter(|git| git.start_time != 0),
        boot_id: worktree.boot_id.clone().unwrap_or_else(|| boot.to_owned()),
        marker: store.marker(worktree.epoch),
    };
    match qarig_platform::kill_recorded_tree(&recorded, boot, GIT_KILL_TIMEOUT).await {
        Ok(RecordedTree::Gone | RecordedTree::Killed) => true,
        Ok(_) => {
            tracing::warn!(path = %worktree.path.display(), "a git process of an unfinished worktree may still run");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, path = %worktree.path.display(), "a git process of an unfinished worktree may still run");
            false
        }
    }
}

/// Removes the worktree of an attempt that was never accepted: ends its git, deletes the
/// directory, then git's record and the node's. Nothing happens to a worktree an agent
/// used, or when there is none. Returns whether nothing is left; if something is, cleaning
/// up tries again.
pub(crate) async fn discard_unused(ctx: &Context, epoch: LeaseEpoch) -> bool {
    let path = match of_epoch(&ctx.store, epoch) {
        Ok(Some(worktree)) => worktree.path,
        Ok(None) => return true,
        Err(e) => {
            tracing::error!(error = %e, "cannot read the recorded worktrees");
            return false;
        }
    };
    let _using = ctx.worktrees.dirs.lock(&path).await;
    discard_locked(ctx, epoch).await
}

/// [`discard_unused`] while the caller holds the worktree's lock.
pub(crate) async fn discard_locked(ctx: &Context, epoch: LeaseEpoch) -> bool {
    let worktree = match of_epoch(&ctx.store, epoch) {
        Ok(Some(worktree)) => worktree,
        Ok(None) => return true,
        Err(e) => {
            tracing::error!(error = %e, "cannot read the recorded worktrees");
            return false;
        }
    };
    if worktree.used || !end_git(&ctx.store, &worktree).await {
        return false;
    }
    if !root_is_there(&worktree.path) {
        return false;
    }
    if let Err(e) = remove_tree(&worktree.path, DISCARD_PATIENCE).await {
        tracing::warn!(error = %e, path = %worktree.path.display(), "an unused worktree cannot be removed yet");
        return false;
    }
    if let Some(repo) = ctx.config.repos.get(&worktree.repo) {
        forget_in_git(&ctx.worktrees.git, &repo.path, &worktree.path).await;
    }
    if let Err(e) = forget(ctx, &worktree).await {
        tracing::error!(error = %e, path = %worktree.path.display(), "an unused worktree is not forgotten yet");
        return false;
    }
    tracing::info!(path = %worktree.path.display(), "removed a worktree no agent used");
    true
}

/// Removes git's own record of the worktree that was at `path`, which must be gone. `repo`
/// is the repository or its git directory. Not `git worktree prune`: that also drops the
/// records of the owner's worktrees whose disk is not there at the moment, and with them
/// the only names of commits made in them.
pub(crate) async fn forget_in_git(git: &Git, repo: &Path, path: &Path) {
    if path.symlink_metadata().is_ok() {
        return;
    }
    // Twice `-f`: git locks a worktree while it creates it.
    let removed = git
        .run(
            GitCommand::new(repo, ["worktree", "remove", "-f", "-f", "--end-of-options"])
                .arg(path)
                .timeout(RECORD_TIMEOUT),
        )
        .await;
    if removed.is_ok() {
        return;
    }
    // git was ended before it noted where the worktree is: its record, named after the
    // directory, does not say, so no git command finds it.
    let common = git
        .run(GitCommand::new(repo, ["rev-parse", "--git-common-dir"]).timeout(RECORD_TIMEOUT))
        .await;
    if let (Ok(common), Some(name)) = (common, path.file_name()) {
        let record = repo.join(common.trim_end()).join("worktrees").join(name);
        if record.is_dir()
            && !record.join("gitdir").exists()
            && let Err(e) = remove_tree(&record, Duration::ZERO).await
        {
            tracing::debug!(error = %e, "git's record of an unfinished worktree stays");
        }
    }
}

/// Deletes a directory with everything in it, without following links, also below paths
/// longer than Windows programs open. A missing one is fine. Tries again for `patience`
/// while files are in use.
///
/// It runs on a thread of its own, which does not hold up the end of the program: what is
/// left is deleted at the next start.
pub(crate) async fn remove_tree(path: &Path, patience: Duration) -> io::Result<()> {
    let path = path.to_path_buf();
    detached(move || {
        let deadline = std::time::Instant::now() + patience;
        loop {
            match remove_tree_now(&path) {
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                result => return result,
            }
        }
    })
    .await
}

/// Runs blocking work on a thread the program does not wait for when it ends.
pub(crate) async fn detached<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("cleanup".to_owned())
        .spawn(move || {
            let _ = done.send(work());
        })?;
    result
        .await
        .unwrap_or_else(|_| Err(io::Error::other("the cleanup thread ended early")))
}

fn remove_tree_now(path: &Path) -> io::Result<()> {
    let Some(path) = full_form(path)? else {
        return Ok(());
    };
    match std::fs::remove_dir_all(&path) {
        #[cfg(unix)]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // Directories without write permission (Go's module cache makes such).
            make_writable(&path);
            std::fs::remove_dir_all(&path)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() => Ok(()),
        result => result,
    }
}

/// The form of an existing directory for file operations below it (on Windows with the
/// `\\?\` prefix, so that long paths work), `None` when it does not exist, and an error
/// when it is not a directory itself: a link is never followed.
pub(crate) fn full_form(path: &Path) -> io::Result<Option<PathBuf>> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "`{}` is not a directory",
            path.display()
        )));
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(Some(std::fs::canonicalize(parent)?.join(name))),
        _ => Err(io::Error::other(format!(
            "`{}` has no parent directory",
            path.display()
        ))),
    }
}

#[cfg(unix)]
fn make_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = dir.symlink_metadata() else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let mode = metadata.permissions().mode();
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // The entry's own type: links are not followed.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&entry.path());
        }
    }
}
