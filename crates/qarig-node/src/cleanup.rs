//! Removing worktrees and job directories that are no longer needed, when the node starts
//! and every hour (ADR 0025). Only directories recorded in `node.db` are ever touched, and
//! launch records are never removed: they are what keeps an attempt from running twice.
//!
//! A worktree an agent used is removed `[node] keep_worktrees_days` after the last job that
//! used it ended, and only when nothing in it would be lost ([`examine`]). Whatever cannot
//! be determined keeps it, and the reason is recorded for `qarig doctor`
//! ([`kept_worktrees`]). A job directory is removed after `[node] keep_job_dirs_days` once
//! the hub has its files, or after [`KEEP_UNSAVED_DAYS`] without, with a notice on the job.
//! What attempts that never started left is removed at once.
//!
//! Ages are judged with an [`AgeClock`]: something is old when two passes an hour apart both
//! find it old, so a clock that jumps ahead for a moment removes nothing. The first pass after
//! a start therefore removes nothing by age.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use qarig_platform::{AgeClock, paths};
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch};
use qarig_protocol::node::NoticeLevel;
use rusqlite::{OptionalExtension, params};

use crate::NodeError;
use crate::context::Context;
use crate::db::{self, DbError};
use crate::executor::{AttemptIds, Executor};
use crate::inspect;
use crate::repos::{Git, GitCommand, GitError, local_refs, object_id};
use crate::store::{NewEvent, epoch_i64, now_ms};
use crate::worktree::{self, State, Worktree, detached, full_form, remove_tree};

/// How often the node looks for directories to remove.
pub(crate) const INTERVAL: Duration = Duration::from_secs(3600);

/// How long a job directory with files the hub never took is kept at least.
pub(crate) const KEEP_UNSAVED_DAYS: u32 = 14;

const DAY_MS: i64 = 24 * 3600 * 1000;

/// How long one git command may take that looks at a whole worktree.
const EXAMINE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The most output read of a command that lists every file of a worktree; more keeps it.
const LIST_LIMIT: usize = 256 * 1024 * 1024;

/// Why nothing in a worktree root counts as gone.
const ROOT_AWAY: &str =
    "the worktree root or its file `.qarig-worktrees` is missing: its disk may not be mounted";

/// What the name of a worktree being deleted ends in.
const REMOVED_SUFFIX: &str = ".rm";

/// How many commits are looked up at once (Windows limits a command line to 32,767
/// characters).
const COMMITS_PER_COMMAND: usize = 200;

/// Cleans up now and every `interval` ([`INTERVAL`] outside tests), until it is dropped.
pub(crate) async fn run(ctx: Arc<Context>, executor: Arc<Executor>, interval: Duration) {
    let mut clock = AgeClock::new(interval);
    loop {
        let judged_at = clock.reading(Instant::now(), now_ms());
        pass(&ctx, &executor, judged_at).await;
        tokio::time::sleep(interval).await;
    }
}

/// One pass over everything recorded. Ages are judged as of `now` (milliseconds since the
/// Unix epoch); with `None` nothing is old.
pub(crate) async fn pass(ctx: &Context, executor: &Executor, now: Option<i64>) {
    match worktree::all(&ctx.store) {
        Ok(rows) => {
            for row in rows {
                clean_worktree(ctx, executor, &row, now).await;
            }
        }
        Err(e) => tracing::error!(error = %e, "cannot read the recorded worktrees"),
    }
    match job_dirs(ctx) {
        Ok(rows) => {
            for row in rows {
                clean_job_dir(ctx, executor, &row, now).await;
            }
        }
        Err(e) => tracing::error!(error = %e, "cannot read the recorded job directories"),
    }
}

/// `days` in milliseconds; `None` for 0, which keeps for good.
fn days(days: u32) -> Option<i64> {
    (days > 0).then(|| i64::from(days) * DAY_MS)
}

// ---- worktrees ----

/// Why a worktree is not removed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stays {
    /// Its time has not come, or a job uses it.
    InTime,
    /// It is old enough, but there is this reason to keep it.
    Because(String),
    /// It does not: it is gone already.
    Gone,
}

fn keep(reason: impl Into<String>) -> Stays {
    Stays::Because(reason.into())
}

/// What cannot be found out keeps a worktree.
fn unchecked(error: impl std::fmt::Display) -> Stays {
    keep(format!("it cannot be checked: {error}"))
}

impl From<DbError> for Stays {
    fn from(error: DbError) -> Self {
        unchecked(error)
    }
}

impl From<GitError> for Stays {
    fn from(error: GitError) -> Self {
        unchecked(error)
    }
}

impl From<io::Error> for Stays {
    fn from(error: io::Error) -> Self {
        unchecked(error)
    }
}

async fn clean_worktree(ctx: &Context, executor: &Executor, listed: &Worktree, now: Option<i64>) {
    let _using = ctx.worktrees.dirs.lock(&listed.path).await;
    // As it is now that no job can be about to use it.
    let row = match worktree::of_epoch(&ctx.store, listed.epoch) {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => {
            tracing::error!(error = %e, "cannot read a recorded worktree");
            return;
        }
    };
    if row.state == State::Removing {
        let reason = continue_removal(ctx, &row).await;
        note(ctx, &row, reason.as_deref());
        return;
    }
    if !row.used {
        if !executor.is_active(row.epoch) && !worktree::discard_locked(ctx, row.epoch).await {
            note(
                ctx,
                &row,
                Some("no agent ever used it, but it cannot be deleted yet"),
            );
        }
        return;
    }
    // Without a time to judge by, what the pass before found stays noted.
    let (Some(age), Some(now)) = (days(ctx.config.node.keep_worktrees_days), now) else {
        return;
    };
    let reason = match examine(ctx, executor, &row, now, age).await {
        Ok(git_dir) => remove(ctx, &row, &git_dir).await,
        Err(Stays::InTime) => None,
        Err(Stays::Because(reason)) => Some(reason),
        Err(Stays::Gone) => {
            // git's own record stays with git, which drops it in time: it may still name
            // commits made there.
            if let Err(e) = worktree::forget(ctx, &row).await {
                tracing::error!(error = %e, "a worktree that is gone is not forgotten yet");
            }
            return;
        }
    };
    note(ctx, &row, reason.as_deref());
}

/// Records why a worktree stays (`None`: its age), for `doctor`.
fn note(ctx: &Context, row: &Worktree, reason: Option<&str>) {
    if let Some(reason) = reason {
        tracing::info!(path = %row.path.display(), reason, "worktree kept");
    }
    let noted = ctx.store.with_conn(|conn| {
        conn.execute(
            "UPDATE worktrees SET checked_at_ms = ?1, kept_reason = ?2 WHERE lease_epoch = ?3",
            params![now_ms(), reason, epoch_i64(row.epoch)],
        )
    });
    if let Err(e) = noted {
        tracing::error!(error = %e, "cannot record why a worktree is kept");
    }
}

/// Decides about a worktree an agent used, with its lock held. It may go only when
///
/// - `age` has passed since the last attempt in it ended, and none is active, being
///   prepared or still has processes there;
/// - it is still the worktree git knows at this place, of the repository registered under the
///   name it was made for, not locked by its owner, with no operation (a rebase, a merge) half
///   done;
/// - it has no submodules, no repository or worktree lies in it, and no other disk is mounted
///   in it;
/// - no file is untracked, apart from those the `.gitignore` files ignore, and `git status`
///   shows no change;
/// - every commit that was ever checked out in it can be reached from a branch, a tag or a
///   remote-tracking branch, or came along with a job (the dispatching machine has it);
/// - at last, the content of every file is that of the commit, whatever its size and time say.
///
/// Returns its repository's git directory, which removing it needs. The stages run in this
/// order: an agent can rewrite the `.git` file, so no command that reads files, and could run a
/// filter the repository's configuration names, runs before [`check_owner`].
async fn examine(
    ctx: &Context,
    executor: &Executor,
    row: &Worktree,
    now: i64,
    age: i64,
) -> Result<PathBuf, Stays> {
    check_use(ctx, executor, &row.path, now, age)?;
    let place = check_place(&row.path)?;
    let look = Look {
        git: &ctx.worktrees.git,
        path: &row.path,
    };
    let owner = check_owner(ctx, &look, row, &place).await?;
    check_registration(&look, &place, &owner).await?;
    check_files(&look, &place, &owner).await?;
    check_commits(&look, &local_refs(&row.path, row.epoch)).await?;
    check_contents(
        &look,
        &ctx.data_dir.join(format!("index-{}", row.epoch.get())),
    )
    .await?;
    // Checking may have taken minutes.
    if executor.uses(&row.path) {
        return Err(Stays::InTime);
    }
    Ok(paths::plain(&owner.common_dir))
}

/// Whether a worktree is still one of the repository it was made from: git in it reads that
/// repository's configuration and no other.
pub(crate) async fn is_own(ctx: &Context, row: &Worktree) -> bool {
    let Ok(place) = check_place(&row.path) else {
        return false;
    };
    let look = Look {
        git: &ctx.worktrees.git,
        path: &row.path,
    };
    check_owner(ctx, &look, row, &place).await.is_ok()
}

/// Whether another version may be checked out in a worktree an agent used, before git reads a
/// file there: it is still the worktree it was made as (an agent can rewrite its `.git` file, and
/// a repository of the agent's could name a filter that would run as the node), nobody holds it,
/// and no file git knows is changed, not even one git was told not to look at. The error says
/// why not. The caller holds its lock.
pub(crate) async fn check_switch(ctx: &Context, row: &Worktree) -> Result<(), String> {
    let checked: Result<(), Stays> = async {
        let look = owned_look(ctx, row).await?;
        let files = look
            .git
            .run(
                look.command(&["ls-files", "-v", "--stage", "-z"])
                    .limit(LIST_LIMIT),
            )
            .await?;
        if let Some(reason) = hidden_file(&files, &row.path) {
            return Err(keep(reason));
        }
        let status = look
            .git
            .output(look.command(&[
                "status",
                "--porcelain",
                "--untracked-files=no",
                "--ignore-submodules=none",
                "--no-renames",
            ]))
            .await?;
        if !status.success || !status.stderr.is_empty() {
            return Err(keep(format!("`git status` says: {}", status.stderr)));
        }
        let changed: Vec<&str> = status.stdout.lines().map(str::trim).collect();
        if !changed.is_empty() {
            let shown = changed[..changed.len().min(MAX_LISTED_CHANGES)].join(", ");
            let more = changed.len().saturating_sub(MAX_LISTED_CHANGES);
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            return Err(keep(format!(
                "it has changes that are not committed: {shown}{more}"
            )));
        }
        Ok(())
    }
    .await;
    said(checked)
}

/// Whether a worktree an agent used is still the one it was made as.
pub(crate) async fn check_own(ctx: &Context, row: &Worktree) -> Result<(), String> {
    said(owned_look(ctx, row).await.map(|_| ()))
}

fn said(checked: Result<(), Stays>) -> Result<(), String> {
    checked.map_err(|stays| match stays {
        Stays::Because(reason) => reason,
        Stays::Gone => "it is gone".to_owned(),
        Stays::InTime => "a job uses it".to_owned(),
    })
}

async fn owned_look<'a>(ctx: &'a Context, row: &'a Worktree) -> Result<Look<'a>, Stays> {
    let place = check_place(&row.path)?;
    let look = Look {
        git: &ctx.worktrees.git,
        path: &row.path,
    };
    let owner = check_owner(ctx, &look, row, &place).await?;
    check_registration(&look, &place, &owner).await?;
    Ok(look)
}

/// How many changed files a refusal names.
const MAX_LISTED_CHANGES: usize = 10;

/// Runs git in a worktree without changing anything there.
struct Look<'a> {
    git: &'a Git,
    path: &'a Path,
}

impl Look<'_> {
    fn command(&self, args: &[&str]) -> GitCommand<'_> {
        let mut command = GitCommand::new(self.path, args)
            .timeout(EXAMINE_TIMEOUT)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1");
        for setting in [
            "core.untrackedCache=false",
            "core.splitIndex=false",
            "core.checkStat=default",
            // Otherwise git skips what lies below long paths, with a warning only.
            "core.longpaths=true",
        ] {
            command = command.setting(setting);
        }
        command
    }

    async fn run(&self, args: &[&str]) -> Result<String, GitError> {
        self.git.run(self.command(args)).await
    }

    /// Whether `git status` shows a change to a tracked file, by the worktree's own index or
    /// by `index`.
    async fn changed(&self, index: Option<&Path>) -> Result<bool, Stays> {
        let mut command = self.command(&[
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--ignore-submodules=none",
            "--no-renames",
        ]);
        if let Some(index) = index {
            command = command.env("GIT_INDEX_FILE", index);
        }
        let status = self.git.output(command).await?;
        if !status.success || !status.stderr.is_empty() {
            return Err(keep(format!("`git status` says: {}", status.stderr)));
        }
        Ok(!status.stdout.is_empty())
    }
}

/// Its age, and who uses it or may still do.
fn check_use(
    ctx: &Context,
    executor: &Executor,
    path: &Path,
    now: i64,
    age: i64,
) -> Result<(), Stays> {
    let last_used = match last_use(ctx, path)? {
        LastUse::InUse => return Err(Stays::InTime),
        LastUse::Ended(at) => at,
        LastUse::Unknown => return Err(keep("no job is recorded that used it")),
        LastUse::Uncertain => {
            return Err(keep(
                "processes of a job in it could not be ended and may still run; it stays until the \
                 machine restarts",
            ));
        }
    };
    if now.saturating_sub(last_used) < age || executor.uses(path) {
        return Err(Stays::InTime);
    }
    Ok(())
}

/// Where a worktree is.
struct Place {
    /// The form for file operations below it ([`full_form`]).
    full: PathBuf,
    /// The form for comparisons ([`paths::resolve`]).
    resolved: PathBuf,
}

/// The directory itself: there, not a link, and where it was made.
fn check_place(path: &Path) -> Result<Place, Stays> {
    let Some(full) = full_form(path)? else {
        return Err(if worktree::root_is_there(path) {
            Stays::Gone
        } else {
            keep(ROOT_AWAY)
        });
    };
    let resolved = paths::resolve(path)?;
    if !same_path(&paths::plain(&resolved), path) {
        return Err(keep(format!(
            "its path leads to `{}` now",
            paths::plain(&resolved).display()
        )));
    }
    let dot_git = full.join(".git").symlink_metadata();
    if !dot_git.is_ok_and(|m| m.is_file()) {
        return Err(keep("its `.git` file was replaced or removed"));
    }
    Ok(Place { full, resolved })
}

/// What git has of a worktree, in the owner's repository.
struct Owner {
    /// git's record of the worktree (`<common_dir>/worktrees/<name>`).
    git_dir: PathBuf,
    /// The repository's git directory.
    common_dir: PathBuf,
}

/// Whose worktree it is: still one of the repository registered under the name it was made
/// for. Runs only commands that read no files.
async fn check_owner(
    ctx: &Context,
    look: &Look<'_>,
    row: &Worktree,
    place: &Place,
) -> Result<Owner, Stays> {
    let dirs = look
        .run(&[
            "rev-parse",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-common-dir",
        ])
        .await?;
    let mut dirs = dirs.lines().map(|line| look.path.join(line));
    let (Some(top), Some(git_dir), Some(common)) = (dirs.next(), dirs.next(), dirs.next()) else {
        return Err(keep("git does not say what it belongs to"));
    };
    let (top, git_dir, common_dir) = (
        paths::resolve(&top)?,
        paths::resolve(&git_dir)?,
        paths::resolve(&common)?,
    );
    if !same_path(&top, &place.resolved)
        || same_path(&git_dir, &common_dir)
        || !paths::is_within(&git_dir, &common_dir)
        || !names_worktree(&git_dir, &place.resolved)
    {
        return Err(keep("it is not a worktree of a repository any more"));
    }
    let Some(registered) = ctx.config.repos.get(&row.repo) else {
        return Err(keep(format!(
            "its repository `{}` is not registered any more",
            row.repo
        )));
    };
    let expected = look
        .git
        .run(
            GitCommand::new(&registered.path, ["rev-parse", "--git-common-dir"])
                .timeout(EXAMINE_TIMEOUT),
        )
        .await?;
    let expected = paths::resolve(&std::fs::canonicalize(
        registered.path.join(expected.trim_end()),
    )?)?;
    if !same_path(&common_dir, &expected) {
        return Err(keep(format!(
            "its `.git` file names another repository than `{}`",
            row.repo
        )));
    }
    Ok(Owner {
        git_dir,
        common_dir,
    })
}

/// What git's record of it holds: no lock, no unfinished operation, no refs of its own.
async fn check_registration(look: &Look<'_>, place: &Place, owner: &Owner) -> Result<(), Stays> {
    if owner.git_dir.join("locked").symlink_metadata().is_ok() {
        return Err(keep("it is locked (`git worktree lock`)"));
    }
    let list = look.run(&["worktree", "list", "--porcelain"]).await?;
    if let Some(reason) = registration_problem(&list, &place.resolved) {
        return Err(keep(reason));
    }
    if let Some(operation) = unfinished_operation(&owner.git_dir) {
        return Err(keep(format!("a git operation is unfinished ({operation})")));
    }
    let own_refs = look
        .run(&[
            "for-each-ref",
            "refs/worktree",
            "refs/bisect",
            "refs/rewritten",
        ])
        .await?;
    if !own_refs.trim().is_empty() {
        return Err(keep("it has refs of its own, which would go with it"));
    }
    Ok(())
}

/// Its files: no submodule, nothing foreign, nothing untracked or changed.
async fn check_files(look: &Look<'_>, place: &Place, owner: &Owner) -> Result<(), Stays> {
    // Submodules, and files `git status` is told not to look at.
    if place.full.join(".gitmodules").symlink_metadata().is_ok()
        || owner.git_dir.join("modules").exists()
    {
        return Err(keep("it has submodules"));
    }
    let files = look
        .git
        .run(
            look.command(&["ls-files", "-v", "--stage", "-z"])
                .limit(LIST_LIMIT),
        )
        .await?;
    if let Some(reason) = hidden_file(&files, &place.full) {
        return Err(keep(reason));
    }

    let scanned = place.full.clone();
    if let Some((what, found)) = detached(move || foreign_place(&scanned, device_of)).await? {
        let found = found.strip_prefix(&place.full).unwrap_or(&found);
        return Err(keep(format!("{what} lies in it: `{}`", found.display())));
    }

    // By the `.gitignore` files alone: what the user's or the repository's private lists hide
    // (`core.excludesFile`, `.git/info/exclude`) is there to lose.
    let untracked = look.command(&[
        "ls-files",
        "--others",
        "--exclude-per-directory=.gitignore",
        "-z",
    ]);
    match look.git.output(untracked).await {
        Ok(list) if list.success && list.stderr.is_empty() && list.stdout.is_empty() => {}
        Ok(list) if !list.stderr.is_empty() => {
            // A warning can mean that git left a directory out.
            return Err(keep(format!("`git ls-files` says: {}", list.stderr)));
        }
        Ok(_) | Err(GitError::TooLong(_)) => return Err(keep("it has untracked files")),
        Err(e) => return Err(e.into()),
    }
    if look.changed(None).await? {
        return Err(keep("it has uncommitted changes"));
    }
    Ok(())
}

/// Every commit that was ever checked out in it is on a branch, a tag or a remote, or below
/// `local`, where the code that came along with its jobs is.
async fn check_commits(look: &Look<'_>, local: &str) -> Result<(), Stays> {
    let mut commits = BTreeSet::new();
    let reflog = look.run(&["rev-list", "--walk-reflogs", "HEAD"]).await?;
    for line in reflog.lines() {
        match object_id(line) {
            Some(id) => commits.insert(id),
            None => return Err(keep("the commits checked out in it cannot be read")),
        };
    }
    if commits.is_empty() {
        return Err(keep("which commits were checked out in it is not known"));
    }
    let head = look
        .run(&["rev-parse", "--verify", "HEAD^{commit}"])
        .await?;
    commits.extend(object_id(&head));
    let commits: Vec<String> = commits.into_iter().collect();
    for chunk in commits.chunks(COMMITS_PER_COMMAND) {
        let mut command = look.command(&["rev-list", "--max-count=1"]);
        for commit in chunk {
            command = command.arg(commit);
        }
        // Not `--all`: that includes this worktree's own HEAD, which goes with it.
        for arg in ["--not", "--branches", "--tags", "--remotes"] {
            command = command.arg(arg);
        }
        command = command.arg(format!("--glob={local}/*")).arg("--");
        let unreachable = look.git.run(command).await?;
        if let Some(commit) = unreachable.lines().next() {
            return Err(keep(format!(
                "commit {} is on no branch, tag or remote",
                commit.get(..12).unwrap_or(commit)
            )));
        }
    }
    Ok(())
}

/// The content of every file is the commit's. With `index`, a file of its own that knows no
/// sizes and times, git compares contents. Last, because it reads every file.
async fn check_contents(look: &Look<'_>, index: &Path) -> Result<(), Stays> {
    let clear = || {
        for path in [index.to_path_buf(), index.with_extension("lock")] {
            let _ = std::fs::remove_file(path);
        }
    };
    clear();
    let read = look
        .git
        .run(
            look.command(&["read-tree", "HEAD"])
                .env("GIT_INDEX_FILE", index),
        )
        .await;
    let changed = match read {
        Ok(_) => look.changed(Some(index)).await,
        Err(e) => Err(e.into()),
    };
    clear();
    if changed? {
        return Err(keep(
            "contents differ from the commit, although sizes and times do not show it",
        ));
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    paths::is_within(a, b) && paths::is_within(b, a)
}

/// Whether git's record of a worktree (`<repository>/worktrees/<name>`) is that of the
/// worktree at `path`: a `.git` file taken from another one would let the checks look at that
/// one's commits.
fn names_worktree(git_dir: &Path, path: &Path) -> bool {
    std::fs::read_to_string(git_dir.join("gitdir")).is_ok_and(|text| {
        // The worktree's `.git` file; git can write it relative to its record.
        let dot_git = paths::plain(git_dir).join(text.trim_end());
        dot_git
            .parent()
            .and_then(|dir| std::fs::canonicalize(dir).ok())
            .is_some_and(|dir| same_path(&dir, path))
    })
}

/// When jobs last used a directory.
enum LastUse {
    /// An attempt in it has not ended.
    InUse,
    /// One has ended, but the node could not end its processes. Which of them still run cannot
    /// be told for certain: one can have left its process group and dropped its environment.
    /// Only a restart of the machine settles it.
    Uncertain,
    /// The latest end of an attempt in it.
    Ended(i64),
    Unknown,
}

/// The attempts whose working directory was `dir` or lies in it. For attempts that have not
/// ended and processes that may still run, also those above it.
fn last_use(ctx: &Context, dir: &Path) -> Result<LastUse, DbError> {
    let boot = ctx.store.boot_id().as_str();
    // Nothing started before the machine did still runs.
    let launches: Vec<(PathBuf, Option<i64>, bool)> = ctx.store.with_conn(|conn| {
        conn.prepare(
            "SELECT working_dir, ended_at_ms, coalesce(tree_gone, 0) = 1 OR boot_id <> ?1
               FROM launches WHERE accepted_at_ms IS NOT NULL AND working_dir IS NOT NULL",
        )?
        .query_map([boot], |row| {
            Ok((
                PathBuf::from(row.get::<_, String>(0)?),
                row.get(1)?,
                row.get(2)?,
            ))
        })?
        .collect()
    })?;
    let mut last = None;
    let mut uncertain = false;
    for (working_dir, ended_at, tree_gone) in launches {
        if !paths::overlaps(&working_dir, dir) {
            continue;
        }
        if ended_at.is_none() {
            return Ok(LastUse::InUse);
        }
        uncertain |= !tree_gone;
        if paths::is_within(&working_dir, dir) {
            last = last.max(ended_at);
        }
    }
    if uncertain {
        return Ok(LastUse::Uncertain);
    }
    Ok(last.map_or(LastUse::Unknown, LastUse::Ended))
}

/// Why the output of `git worktree list --porcelain` speaks against removing the worktree
/// at `path`: git does not know it, or another one lies in it.
fn registration_problem(list: &str, path: &Path) -> Option<String> {
    let mut known = false;
    for line in list.lines() {
        if let Some(other) = line.strip_prefix("worktree ") {
            let Ok(other) = paths::resolve(Path::new(other)) else {
                continue;
            };
            let current_is_this = same_path(&other, path);
            known |= current_is_this;
            if !current_is_this && paths::is_within(&other, path) {
                return Some(format!(
                    "another worktree lies in it: `{}`",
                    paths::plain(&other).display()
                ));
            }
        }
    }
    (!known).then(|| "git does not list it as a worktree".to_owned())
}

/// The file in a worktree's git directory that says an operation is half done; such an
/// operation may hold changes nothing else names (`rebase --autostash`).
fn unfinished_operation(git_dir: &Path) -> Option<&'static str> {
    [
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "MERGE_HEAD",
        "MERGE_AUTOSTASH",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
    ]
    .into_iter()
    .find(|name| git_dir.join(name).symlink_metadata().is_ok())
}

/// Reads `git ls-files -v --stage -z`: a submodule, or a file whose changes `git status`
/// does not show (`update-index --assume-unchanged`, `--skip-worktree`).
fn hidden_file(list: &str, worktree: &Path) -> Option<String> {
    for entry in list.split('\0').filter(|entry| !entry.is_empty()) {
        let Some((facts, name)) = entry.split_once('\t') else {
            return Some("its files cannot be listed".to_owned());
        };
        let mut facts = facts.split(' ');
        let (tag, mode) = (facts.next().unwrap_or_default(), facts.next());
        if mode == Some("160000") {
            return Some("it has submodules".to_owned());
        }
        // `S` alone: a sparse checkout left the file out.
        let hidden = tag.chars().any(|c| c.is_ascii_lowercase())
            || (tag == "S" && worktree.join(name).symlink_metadata().is_ok());
        if hidden {
            return Some(format!("git is told not to look for changes in `{name}`"));
        }
    }
    None
}

/// The device a directory lies on; the same for all where that cannot matter: on Windows a
/// disk mounted in a directory is a link, which is not followed.
fn device_of(dir: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(dir.symlink_metadata()?.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(0)
    }
}

/// The first place below `root` that is not the worktree's own: a repository (also a bare
/// one) or another worktree, or a directory on another device than `root`, such as a mounted
/// disk. The worktree's own `.git` does not count. Links are not followed: what they lead to
/// stays. Any directory that cannot be read is an error.
fn foreign_place(
    root: &Path,
    device: impl Fn(&Path) -> io::Result<u64>,
) -> io::Result<Option<(&'static str, PathBuf)>> {
    const REPOSITORY: &str = "another repository or worktree";
    let home = device(root)?;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if device(&dir)? != home {
            return Ok(Some(("another disk", dir)));
        }
        let (mut head, mut objects, mut refs) = (false, false, false);
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let is_dir = entry.file_type()?.is_dir();
            if name.eq_ignore_ascii_case(".git") {
                if dir != root {
                    return Ok(Some((REPOSITORY, dir)));
                }
                continue;
            }
            head |= name == "HEAD" && !is_dir;
            objects |= name == "objects" && is_dir;
            refs |= name == "refs" && is_dir;
            if is_dir {
                pending.push(entry.path());
            }
        }
        if head && objects && refs {
            return Ok(Some((REPOSITORY, dir)));
        }
    }
    Ok(None)
}

fn removed_form(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(REMOVED_SUFFIX);
    path.with_file_name(name)
}

/// Marks a worktree as being removed, or as `ready` again.
fn mark_removing(ctx: &Context, row: &Worktree, removing: bool) -> Result<(), DbError> {
    let (state, at) = if removing {
        ("removing", Some(now_ms()))
    } else {
        ("ready", None)
    };
    ctx.store.with_conn(|conn| {
        conn.execute(
            "UPDATE worktrees SET state = ?1, removing_at_ms = ?2 WHERE lease_epoch = ?3",
            params![state, at, epoch_i64(row.epoch)],
        )
    })?;
    Ok(())
}

/// Records that a worktree marked for removal stays. Should this fail, the next pass sees that
/// nothing was renamed.
fn unmark(ctx: &Context, row: &Worktree) {
    if let Err(e) = mark_removing(ctx, row, false) {
        tracing::error!(error = %e, "cannot record that a worktree stays");
    }
}

/// Removes an examined worktree: marks it, renames it, deletes it, then git's record.
/// Renaming fails on Windows while a program uses something in it, and then nothing has
/// happened. The mark comes first so that after a crash a renamed directory is known to be
/// the node's. Returns why it stays, if it does.
async fn remove(ctx: &Context, row: &Worktree, git_dir: &Path) -> Option<String> {
    let renamed = removed_form(&row.path);
    if renamed.symlink_metadata().is_ok() {
        return Some(format!("`{}` is in the way", renamed.display()));
    }
    if let Err(e) = mark_removing(ctx, row, true) {
        return Some(format!("its removal cannot be recorded: {e}"));
    }
    if let Err(e) = std::fs::rename(&row.path, &renamed) {
        unmark(ctx, row);
        return Some(format!("it is in use: {e}"));
    }
    finish_removal(ctx, row, &renamed, Some(git_dir)).await
}

/// Goes on with a removal a crash or an error interrupted.
async fn continue_removal(ctx: &Context, row: &Worktree) -> Option<String> {
    if !worktree::root_is_there(&row.path) {
        return Some(format!("its removal is not finished, and {ROOT_AWAY}"));
    }
    let renamed = removed_form(&row.path);
    if renamed.symlink_metadata().is_err() && row.path.symlink_metadata().is_ok() {
        // Marked, but not renamed. Someone may have used it since: examined again next time.
        unmark(ctx, row);
        return None;
    }
    finish_removal(ctx, row, &renamed, None).await
}

async fn finish_removal(
    ctx: &Context,
    row: &Worktree,
    renamed: &Path,
    git_dir: Option<&Path>,
) -> Option<String> {
    if let Err(e) = remove_tree(renamed, Duration::from_secs(1)).await {
        return Some(format!(
            "its removal is not finished, `{}` is left: {e}",
            renamed.display()
        ));
    }
    let registered = ctx.config.repos.get(&row.repo).map(|r| r.path.as_path());
    if let Some(repo) = git_dir.or(registered) {
        worktree::forget_in_git(&ctx.worktrees.git, repo, &row.path).await;
    }
    if let Err(e) = worktree::forget(ctx, row).await {
        return Some(e);
    }
    tracing::info!(path = %row.path.display(), "worktree removed");
    None
}

// ---- job directories ----

/// A job directory that was not removed yet, with what its launch record says.
#[derive(Debug, Clone)]
struct JobDirRow {
    path: PathBuf,
    ids: AttemptIds,
    /// The kinds of files that were not uploaded.
    pending: Vec<&'static str>,
    /// Whether the attempt was accepted and its agent may have started.
    started: bool,
    ended_at: Option<i64>,
    /// Whether it belongs to an earlier registration of the node, whose hub or name no
    /// longer hears of it.
    foreign: bool,
}

const JOB_DIRS: &str = "SELECT d.path, d.lease_epoch, d.job, d.attempt, d.raw_output_state,
        d.transcript_state, d.otel_state, d.evidence_state,
        l.accepted_at_ms IS NOT NULL AND coalesce(l.process_end, '') <> 'not_started',
        l.ended_at_ms, coalesce(l.foreign_attempt, 0)
   FROM job_dirs d LEFT JOIN launches l ON l.lease_epoch = d.lease_epoch
  WHERE d.removed_at_ms IS NULL";

fn job_dir_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobDirRow> {
    let mut pending = Vec::new();
    for (column, what) in [
        (4, "raw output"),
        (5, "transcript"),
        (6, "telemetry"),
        (7, "evidence"),
    ] {
        if row.get::<_, String>(column)? == "pending" {
            pending.push(what);
        }
    }
    let number = |i: i64| u64::try_from(i).unwrap_or_default();
    Ok(JobDirRow {
        path: PathBuf::from(row.get::<_, String>(0)?),
        ids: AttemptIds {
            epoch: LeaseEpoch::new(number(row.get(1)?)),
            job: JobId::new(number(row.get(2)?)),
            attempt: AttemptNo::new(row.get(3)?),
        },
        pending,
        started: row.get(8)?,
        ended_at: row.get(9)?,
        foreign: row.get(10)?,
    })
}

/// The job directories that were not removed yet, oldest first.
fn job_dirs(ctx: &Context) -> Result<Vec<JobDirRow>, DbError> {
    ctx.store.with_conn(|conn| {
        conn.prepare(&format!("{JOB_DIRS} ORDER BY d.lease_epoch"))?
            .query_map([], job_dir_row)?
            .collect()
    })
}

fn job_dir_of(ctx: &Context, epoch: LeaseEpoch) -> Result<Option<JobDirRow>, DbError> {
    ctx.store.with_conn(|conn| {
        conn.query_row(
            &format!("{JOB_DIRS} AND d.lease_epoch = ?1"),
            [epoch_i64(epoch)],
            job_dir_row,
        )
        .optional()
    })
}

/// Records that a job directory was removed, together with `events`.
fn note_removed(ctx: &Context, epoch: LeaseEpoch, events: Vec<NewEvent>) {
    let marked = ctx.store.commit(events, |tx, _| {
        tx.execute(
            "UPDATE job_dirs SET removed_at_ms = ?1 WHERE lease_epoch = ?2",
            params![now_ms(), epoch_i64(epoch)],
        )
    });
    if let Err(e) = marked {
        tracing::error!(error = %e, "cannot record that a job directory was removed");
    }
}

async fn clean_job_dir(ctx: &Context, executor: &Executor, row: &JobDirRow, now: Option<i64>) {
    if !row.started {
        discard_job_dir(ctx, executor, row.ids.epoch).await;
        return;
    }
    let (Some(age), Some(ended_at), Some(now)) =
        (days(ctx.config.node.keep_job_dirs_days), row.ended_at, now)
    else {
        return;
    };
    let age = if row.pending.is_empty() {
        age
    } else {
        age.max(i64::from(KEEP_UNSAVED_DAYS) * DAY_MS)
    };
    if now.saturating_sub(ended_at) < age || executor.is_active(row.ids.epoch) {
        return;
    }
    // No upload reads from it meanwhile.
    let Some(_collecting) = executor.begin_collect(row.ids.epoch, &[]) else {
        return;
    };
    let _using = ctx.worktrees.dirs.lock(&row.path).await;
    if !delete_job_dir(ctx, &row.path).await {
        return;
    }
    // After the deletion: should the node stop in between, the next pass finds nothing to
    // delete and says it then.
    let events = if row.pending.is_empty() || row.foreign {
        Vec::new()
    } else {
        vec![executor.notice(
            NoticeLevel::Warning,
            "files_not_saved",
            &format!(
                "the job directory was removed {} days after the job ended, although the hub never \
                 took these files, which are lost: {}",
                now.saturating_sub(ended_at) / DAY_MS,
                row.pending.join(", ")
            ),
            Some(row.ids),
        )]
    };
    note_removed(ctx, row.ids.epoch, events);
}

/// Removes the job directory of an attempt whose agent never started; nothing of it is
/// uploaded. Anything else stays.
pub(crate) async fn discard_job_dir(ctx: &Context, executor: &Executor, epoch: LeaseEpoch) {
    let row = match job_dir_of(ctx, epoch) {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(error = %e, "cannot read the recorded job directories");
            return;
        }
    };
    let Some(row) = row.filter(|row| !row.started) else {
        return;
    };
    let _using = ctx.worktrees.dirs.lock(&row.path).await;
    // The hub may have sent the attempt again after a restart of the node.
    if executor.is_active(epoch) || !delete_job_dir(ctx, &row.path).await {
        return;
    }
    note_removed(ctx, epoch, Vec::new());
}

/// Deletes a recorded job directory, which must lie in the node's `jobs/`.
async fn delete_job_dir(ctx: &Context, path: &Path) -> bool {
    let jobs = ctx.data_dir.join(qarig_runtimes::JobDir::JOBS_DIR_NAME);
    let in_jobs = path.parent().is_some_and(|parent| {
        matches!((paths::resolve(parent), paths::resolve(&jobs)), (Ok(a), Ok(b)) if same_path(&a, &b))
    });
    if !in_jobs {
        tracing::warn!(path = %path.display(), "a recorded job directory lies elsewhere; it stays");
        return false;
    }
    match remove_tree(path, Duration::from_secs(1)).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "a job directory cannot be removed yet");
            false
        }
    }
}

// ---- doctor ----

/// A worktree the node keeps although it is old enough to be removed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeptWorktree {
    /// The worktree.
    pub path: PathBuf,
    /// Why it stays.
    pub reason: String,
}

/// The worktrees the node program kept at its latest look, with the reasons, read from
/// `node.db` in the node's data directory `node_dir`. The database is only read, also while
/// the node program runs; without one, or with one of an earlier version, the list is
/// empty.
pub fn kept_worktrees(node_dir: &Path) -> Result<Vec<KeptWorktree>, NodeError> {
    let read = || -> Result<Vec<KeptWorktree>, DbError> {
        match inspect::open(node_dir)? {
            Some(conn) if db::schema_version(&conn)? >= 3 => Ok(kept(&conn)?),
            _ => Ok(Vec::new()),
        }
    };
    Ok(read()?)
}

fn kept(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<KeptWorktree>> {
    conn.prepare(
        "SELECT path, kept_reason FROM worktrees WHERE kept_reason IS NOT NULL ORDER BY path",
    )?
    .query_map([], |row| {
        Ok(KeptWorktree {
            path: PathBuf::from(row.get::<_, String>(0)?),
            reason: row.get(1)?,
        })
    })?
    .collect()
}

#[cfg(test)]
mod tests;
