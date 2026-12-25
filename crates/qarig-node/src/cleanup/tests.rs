//! Every rule that keeps a worktree, with real git in temporary directories. Each case is
//! kept by one rule only: without that rule its test fails. A worktree with nothing to keep
//! lies next to each and must go, so that a rule which keeps everything fails too.

use qarig_protocol::config::{NodeConfig, RepoDef};
use qarig_protocol::ids::{BootId, RepoName};
use qarig_runtimes::RuntimeRegistry;
use serde_json::Value;

use super::*;
use crate::blob::BlobClient;
use crate::store::{OutboxLimits, Store};
use crate::testgit::{TestGit, TestRepo};
use crate::writer::EventQueue;

/// The boot id of the node under test: the real one, so that recorded processes compare.
fn boot_id() -> String {
    qarig_platform::boot_id().unwrap_or_else(|_| "boot".to_owned())
}

struct Fixture {
    ctx: Arc<Context>,
    executor: Arc<Executor>,
    git: TestGit,
    repo: TestRepo,
    root: PathBuf,
    now: i64,
    dir: tempfile::TempDir,
}

fn check<T, E: std::fmt::Display>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|e| panic!("{e}"))
}

fn fixture_with(configure: impl FnOnce(&mut NodeConfig)) -> Fixture {
    let dir = check(tempfile::Builder::new().prefix("cw").tempdir());
    // As the node records paths: resolved, in plain form.
    let base = paths::plain(&check(paths::resolve(dir.path())));
    let node_dir = base.join("home").join("node");
    let root = base.join("wt");
    for path in [&node_dir, &root] {
        check(std::fs::create_dir_all(path));
    }
    check(std::fs::write(root.join(worktree::ROOT_MARKER), ""));
    let git = TestGit::new(&base);
    let repo = git.repository();
    let mut config = NodeConfig::default();
    config.repos.insert(
        RepoName::new("app"),
        RepoDef {
            path: repo.app.clone(),
        },
    );
    config.node.worktree_root = Some(root.clone());
    configure(&mut config);
    let store = Arc::new(check(Store::open(
        check(db::open_in_memory()),
        BootId::new(boot_id()),
        qarig_runtimes::Redactor::default(),
        OutboxLimits::default(),
    )));
    let (events, _writer) = EventQueue::start(store.clone());
    let url = check(url::Url::parse("ws://127.0.0.1:9/v1/node"));
    let mut ctx = Context::new(
        store,
        events,
        config,
        node_dir,
        RuntimeRegistry::new(),
        BlobClient::new(&url),
    );
    ctx.worktrees.git = git.runner();
    let ctx = Arc::new(ctx);
    Fixture {
        executor: Executor::new(ctx.clone()),
        ctx,
        git,
        repo,
        root,
        now: now_ms(),
        dir,
    }
}

fn fixture() -> Fixture {
    fixture_with(|_| {})
}

impl Fixture {
    fn sql(&self, sql: &str) {
        check(self.ctx.store.with_conn(|conn| conn.execute_batch(sql)));
    }

    /// A worktree of `main` whose job ended `days` ago.
    fn worktree(&self, epoch: i64, days: i64) -> PathBuf {
        self.worktree_at(epoch, days, "main")
    }

    fn worktree_at(&self, epoch: i64, days: i64, commit: &str) -> PathBuf {
        let path = self.root.join(format!("app-{epoch}-{epoch}"));
        self.git.run(
            &self.repo.app,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &path.to_string_lossy(),
                commit,
            ],
        );
        let head = self.git.run(&path, &["rev-parse", "HEAD"]);
        let shown = path.to_string_lossy().into_owned();
        let ended = self.now - days * DAY_MS;
        check(self.ctx.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO worktrees (path, repo, lease_epoch, git_commit, boot_id, state,
                                        created_at_ms, ready_at_ms)
                 VALUES (?1, 'app', ?2, ?3, 'b', 'ready', 1, 1)",
                params![shown, epoch, head],
            )?;
            conn.execute(
                "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state, working_dir,
                                       boot_id, marker, accepted_at_ms, ended_at_ms, outcome,
                                       process_end, tree_gone)
                 VALUES (?1, ?1, 1, 't', 'codex', 'ended', ?2, ?3, 'm-' || ?1, 1, ?4, 'completed',
                         'exited', 1)",
                params![epoch, shown, boot_id(), ended],
            )
        }));
        path
    }

    async fn pass(&self) {
        pass(&self.ctx, &self.executor, Some(self.now)).await;
    }

    fn reason(&self, path: &Path) -> Option<String> {
        check(self.ctx.store.with_conn(kept))
            .into_iter()
            .find(|kept| kept.path == path)
            .map(|kept| kept.reason)
    }

    fn recorded(&self, path: &Path) -> bool {
        check(worktree::all(&self.ctx.store))
            .iter()
            .any(|row| row.path == path)
    }

    fn known_to_git(&self, path: &Path) -> bool {
        let list = self
            .git
            .run(&self.repo.app, &["worktree", "list", "--porcelain"]);
        list.lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|known| {
                paths::resolve(Path::new(known)).is_ok_and(|known| paths::plain(&known) == *path)
            })
    }

    /// Runs `change` in a worktree that is old enough, cleans up, and checks that the
    /// worktree stays as it is, for a reason that contains `expected`, while one without
    /// anything to keep goes.
    async fn keeps(&self, expected: &str, change: impl FnOnce(&Path)) -> PathBuf {
        let epoch: i64 = check(self.ctx.store.with_conn(|conn| {
            conn.query_row(
                "SELECT coalesce(max(lease_epoch), 0) + 1 FROM launches",
                [],
                |r| r.get(0),
            )
        }));
        let path = self.worktree(epoch, 8);
        let other = self.worktree(epoch + 1, 8);
        change(&path);
        let before = snapshot(&path);
        self.pass().await;
        assert!(path.is_dir(), "{expected}: removed");
        assert_eq!(snapshot(&path), before, "{expected}: changed");
        let reason = self.reason(&path).unwrap_or_default();
        assert!(reason.contains(expected), "`{reason}` is not `{expected}`");
        assert!(self.recorded(&path));
        assert!(!other.exists(), "{expected}: {:?}", self.reason(&other));
        path
    }
}

/// The names and contents of what lies in a directory.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in check(std::fs::read_dir(&dir)).flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push(path.clone());
                found.push((path, None));
            } else {
                found.push((path.clone(), std::fs::read(&path).ok()));
            }
        }
    }
    found.sort();
    found
}

fn write(path: PathBuf, text: &str) {
    if let Some(parent) = path.parent() {
        check(std::fs::create_dir_all(parent));
    }
    check(std::fs::write(path, text));
}

#[tokio::test]
async fn a_worktree_with_nothing_to_keep_goes_after_its_time() {
    let f = fixture();
    let old = f.worktree(1, 8);
    let young = f.worktree(2, 6);
    // Build output, a read-only file and a path longer than Windows programs open.
    write(old.join("out").join("app.bin"), "built");
    let read_only = old.join("out").join("ro");
    write(read_only.clone(), "x");
    let mut permissions = check(read_only.metadata()).permissions();
    permissions.set_readonly(true);
    check(std::fs::set_permissions(&read_only, permissions));
    let mut deep = check(std::fs::canonicalize(old.join("out")));
    for _ in 0..12 {
        deep.push("d".repeat(40));
        check(std::fs::create_dir(&deep));
    }
    check(std::fs::write(deep.join("file"), "deep"));
    // A directory nobody may write to, as Go's module cache has them.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        write(old.join("out").join("mod").join("m.go"), "m");
        let closed = std::fs::Permissions::from_mode(0o555);
        check(std::fs::set_permissions(
            old.join("out").join("mod"),
            closed,
        ));
    }
    // Links lead out of it; what they lead to stays.
    let outside = f.root.with_file_name("outside");
    write(outside.join("precious"), "keep me");
    link_dir(&outside, &old.join("out").join("link"));
    // Work on a branch stays with the branch.
    f.git.run(&old, &["switch", "--quiet", "-c", "fix"]);
    let fix = f.git.commit(&old, "fix.txt", "fixed\n");
    // Hooks of the configuration do not run for the node either.
    let hook_ran = f.root.with_file_name("hook-ran");
    let hook = format!("echo x > '{}'", shell(&hook_ran));
    f.git
        .run(&f.repo.app, &["config", "hook.own.command", &hook]);
    for event in ["reference-transaction", "post-index-change"] {
        f.git
            .run(&f.repo.app, &["config", "--add", "hook.own.event", event]);
    }
    // Directories nobody recorded, and a worktree of the owner's whose disk is away.
    write(f.root.join("theirs").join("notes"), "mine");
    write(f.root.join("app-9-9").join("notes"), "mine");
    write(f.root.join("app-2-2.rm").join("notes"), "mine");
    let away = f.root.with_file_name("away");
    f.git.run(
        &f.repo.app,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &away.to_string_lossy(),
        ],
    );
    check(std::fs::remove_dir_all(&away));

    let _ = std::fs::remove_file(&hook_ran);
    f.pass().await;
    assert!(!hook_ran.exists(), "a hook ran");
    assert!(!old.exists(), "{:?}", f.reason(&old));
    assert!(!removed_form(&old).exists());
    assert!(!f.recorded(&old) && !f.known_to_git(&old));
    assert_eq!(f.git.run(&f.repo.app, &["rev-parse", "fix"]), fix);
    assert!(outside.join("precious").is_file(), "a link was followed");
    assert!(young.join("a.txt").is_file() && f.recorded(&young));
    assert_eq!(f.reason(&young), None);
    for theirs in ["theirs", "app-9-9", "app-2-2.rm"] {
        assert!(f.root.join(theirs).join("notes").is_file(), "{theirs}");
    }
    let list = f.git.run(&f.repo.app, &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains("away"),
        "the owner's worktree was pruned: {list}"
    );
    let launches: i64 = check(
        f.ctx
            .store
            .with_conn(|conn| conn.query_row("SELECT count(*) FROM launches", [], |r| r.get(0))),
    );
    assert_eq!(launches, 2, "launch records are never removed");
}

#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) {
    check(std::os::unix::fs::symlink(target, link));
}

/// A junction, which needs no privilege.
#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) {
    let status = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status();
    assert!(status.is_ok_and(|s| s.success()));
}

#[tokio::test]
async fn zero_days_keep_worktrees_for_good() {
    let f = fixture_with(|config| config.node.keep_worktrees_days = 0);
    let path = f.worktree(1, 1000);
    f.pass().await;
    assert!(path.join("a.txt").is_file());
}

#[tokio::test]
async fn changed_and_untracked_files_keep_it() {
    let f = fixture();
    let expected = "uncommitted";
    f.keeps(expected, |w| write(w.join("a.txt"), "changed\n"))
        .await;
    f.keeps("untracked", |w| write(w.join("dir").join("new.txt"), "n"))
        .await;
    f.keeps(expected, |w| check(std::fs::remove_file(w.join("a.txt"))))
        .await;
    // What the user's configuration hides is still there to lose.
    f.git
        .configure("[status]\n\tshowUntrackedFiles = no\n\trelativePaths = true\n");
    f.keeps("untracked", |w| write(w.join("new.txt"), "n"))
        .await;
    let ignore = f.root.with_file_name("ignore");
    write(ignore.clone(), "*.log\n");
    f.git.configure(&format!(
        "[core]\n\texcludesFile = \"{}\"\n",
        ignore.to_string_lossy().replace('\\', "/")
    ));
    f.keeps("untracked", |w| write(w.join("run.log"), "n"))
        .await;
}

#[tokio::test]
async fn files_git_is_told_not_to_look_at_keep_it() {
    let f = fixture();
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        f.keeps("not to look for changes", |w| {
            f.git.run(w, &["update-index", flag, "a.txt"]);
            write(w.join("a.txt"), "changed\n");
        })
        .await;
    }
}

#[tokio::test]
async fn commits_no_branch_or_remote_has_keep_it() {
    let f = fixture();
    let expected = "is on no branch, tag or remote";
    f.keeps(expected, |w| {
        f.git.commit(w, "work.txt", "w\n");
    })
    .await;
    // Not checked out any more: only the reflog knows it.
    f.keeps(expected, |w| {
        f.git.commit(w, "work.txt", "2\n");
        f.git.run(w, &["reset", "--quiet", "--hard", "main"]);
    })
    .await;
    f.keeps("not known", |w| {
        f.git.run(w, &["reflog", "expire", "--expire=now", "HEAD"]);
    })
    .await;
    f.keeps("refs of its own", |w| {
        let commit = f.git.commit(w, "work.txt", "3\n");
        f.git.run(w, &["update-ref", "refs/worktree/mine", &commit]);
        f.git.run(&f.repo.app, &["branch", "saved", &commit]);
    })
    .await;
}

/// Code that came along with a job is the dispatching machine's; what an agent committed on top
/// of it is only here.
#[tokio::test]
async fn commits_on_top_of_local_code_keep_it() {
    let f = fixture();
    f.keeps("is on no branch, tag or remote", |w| {
        let name = w.file_name().unwrap_or_default().to_string_lossy();
        let epoch = check(name.rsplit('-').next().unwrap_or_default().parse());
        let sent = f.git.commit(w, "sent.txt", "s\n");
        let kept = format!("{}/9/code", local_refs(w, LeaseEpoch::new(epoch)));
        f.git.run(&f.repo.app, &["update-ref", &kept, &sent]);
        f.git.commit(w, "work.txt", "w\n");
    })
    .await;
}

#[tokio::test]
async fn repositories_and_worktrees_inside_keep_it() {
    let f = fixture();
    let expected = "lies in it";
    f.keeps(expected, |w| {
        check(std::fs::create_dir_all(w.join("out")));
        f.git.run(&w.join("out"), &["init", "--quiet", "nested"]);
    })
    .await;
    f.keeps(expected, |w| {
        check(std::fs::create_dir_all(w.join("out")));
        f.git
            .run(&w.join("out"), &["init", "--quiet", "--bare", "nested"]);
    })
    .await;
    // A worktree of another repository, and one of this repository whose files are away.
    f.keeps(expected, |w| {
        let inner = w.join("out").join("other");
        f.git.run(
            &f.repo.seed,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &inner.to_string_lossy(),
            ],
        );
    })
    .await;
    f.keeps("another worktree lies in it", |w| {
        let inner = w.join("out").join("own");
        f.git.run(
            &f.repo.app,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &inner.to_string_lossy(),
            ],
        );
        check(std::fs::remove_dir_all(&inner));
    })
    .await;
}

#[tokio::test]
async fn submodules_keep_it() {
    let f = fixture();
    let commit = f.repo.main.clone();
    // Commits on branches, so only the submodule keeps the worktree.
    f.keeps("submodules", |w| {
        f.git.run(w, &["switch", "--quiet", "-c", "with-link"]);
        f.git.run(
            w,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},sub"),
            ],
        );
        f.git.run(w, &["commit", "--quiet", "-m", "link"]);
        check(std::fs::create_dir(w.join("sub")));
        assert_eq!(f.git.run(w, &["status", "--porcelain"]), "");
    })
    .await;
    f.keeps("submodules", |w| {
        f.git.run(w, &["switch", "--quiet", "-c", "with-modules"]);
        f.git.commit(
            w,
            ".gitmodules",
            "[submodule \"s\"]\n\tpath = s\n\turl = ./s\n",
        );
    })
    .await;
}

#[tokio::test]
async fn what_the_owner_or_git_holds_keeps_it() {
    let f = fixture();
    f.keeps("locked", |w| {
        f.git
            .run(&f.repo.app, &["worktree", "lock", &w.to_string_lossy()]);
    })
    .await;
    f.keeps("unfinished (rebase-merge)", |w| {
        let git_dir = f.git.run(w, &["rev-parse", "--absolute-git-dir"]);
        check(std::fs::create_dir(
            Path::new(&git_dir).join("rebase-merge"),
        ));
    })
    .await;
    f.keeps("is in the way", |w| {
        check(std::fs::create_dir(removed_form(w)));
    })
    .await;
    // Not the worktree the node made any more.
    f.keeps("`.git` file was replaced", |w| {
        check(std::fs::remove_file(w.join(".git")));
        f.git.run(w, &["init", "--quiet"]);
    })
    .await;
    f.keeps("not a worktree of a repository any more", |w| {
        // It says it is another worktree, so git would look at that one's commits.
        let other = f.root.with_file_name("moved");
        f.git.run(
            &f.repo.app,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &other.to_string_lossy(),
            ],
        );
        check(std::fs::copy(other.join(".git"), w.join(".git")));
    })
    .await;
}

#[tokio::test]
async fn whatever_cannot_be_checked_keeps_it() {
    let f = fixture();
    f.keeps("cannot be checked", |w| {
        let git_dir = f.git.run(w, &["rev-parse", "--absolute-git-dir"]);
        check(std::fs::write(Path::new(&git_dir).join("index"), "garbage"));
    })
    .await;
    f.keeps("cannot be checked", |w| {
        check(std::fs::write(w.join(".git"), "gitdir: /nowhere\n"));
    })
    .await;
}

/// Removing by force is only for worktrees no agent used, whoever asks for it.
#[tokio::test]
async fn a_used_worktree_is_never_discarded() {
    let f = fixture();
    let used = f.worktree(1, 1000);
    let unused = f.worktree(2, 1000);
    f.sql("DELETE FROM launches WHERE lease_epoch = 2");
    assert!(!worktree::discard_unused(&f.ctx, LeaseEpoch::new(1)).await);
    assert!(worktree::discard_unused(&f.ctx, LeaseEpoch::new(2)).await);
    assert!(used.join("a.txt").is_file() && f.recorded(&used));
    assert!(!unused.exists() && !f.recorded(&unused));
}

/// What only the owner's own list for the repository ignores is not build output the
/// repository knows of.
#[tokio::test]
async fn files_only_the_owners_exclude_list_hides_keep_it() {
    let f = fixture();
    write(
        f.repo.app.join(".git").join("info").join("exclude"),
        "notes/\n",
    );
    f.keeps("untracked", |w| {
        write(w.join("notes").join("plan.txt"), "n")
    })
    .await;
}

/// An agent that may write in its worktree only can still rewrite the `.git` file there. The
/// node runs nothing the configuration of the repository it then names asks for, and does
/// not believe what that repository says.
#[tokio::test]
async fn a_git_file_that_names_another_repository_keeps_it() {
    let f = fixture();
    let ran = f.root.with_file_name("ran");
    let script = f.root.with_file_name("clean.sh");
    write(
        script.clone(),
        &format!("echo x > '{}'\ncat\n", shell(&ran)),
    );
    let evil = f.root.with_file_name("evil");
    f.keeps("another repository", |w| {
        let clone = [
            "clone",
            "--quiet",
            &f.repo.app.to_string_lossy(),
            &evil.to_string_lossy(),
        ]
        .map(str::to_owned);
        f.git
            .run(&f.repo.app, &clone.each_ref().map(String::as_str));
        f.git.run(
            &evil,
            &[
                "config",
                "filter.x.clean",
                &format!("sh '{}'", shell(&script)),
            ],
        );
        write(
            evil.join(".git").join("info").join("attributes"),
            "* filter=x\n",
        );
        // A worktree of that repository, moved to where the node's is.
        let made = f.root.with_file_name("made");
        f.git.run(
            &evil,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &made.to_string_lossy(),
            ],
        );
        let record = evil.join(".git").join("worktrees").join("made");
        write(record.join("gitdir"), &format!("{}/.git\n", shell(w)));
        check(std::fs::copy(made.join(".git"), w.join(".git")));
        let _ = std::fs::remove_file(&ran);
        // Something to look at again, so that git would run the filter.
        write(w.join("a.txt"), "a\n");
    })
    .await;
    assert!(!ran.exists(), "a filter the agent chose ran");
}

fn shell(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// `git status` believes size and time. An edit that restores both is found by content.
#[tokio::test]
async fn an_edit_that_hides_from_git_status_keeps_it() {
    let f = fixture();
    f.keeps("contents differ", |w| {
        let file = w.join("a.txt");
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(1000);
        let set_time = || {
            let open = check(std::fs::File::options().write(true).open(&file));
            check(open.set_modified(long_ago));
        };
        // On Unix git also compares the time of the last change of any kind, unless the
        // owner's configuration says otherwise.
        f.git.run(w, &["config", "core.trustctime", "false"]);
        set_time();
        f.git.run(w, &["update-index", "--refresh"]);
        write(file.clone(), "b\n");
        set_time();
        assert_eq!(f.git.run(w, &["status", "--porcelain"]), "");
    })
    .await;
}

/// Processes of an ended attempt that could not be ended may still use its directory. Which of
/// them run cannot be told for certain, also when none is found: only a restart of the machine
/// ends that.
#[tokio::test]
async fn processes_that_may_still_run_keep_it() {
    let f = fixture();
    let found = f.worktree(1, 8);
    let not_found = f.worktree(2, 8);
    let restarted = f.worktree(3, 8);
    let open = f.worktree(4, 8);
    let me = check(qarig_platform::process_identity(std::process::id()))
        .unwrap_or_else(|| panic!("this process does not run"));
    f.sql(&format!(
        "UPDATE launches SET tree_gone = 0, pid = {0}, process_start_time = {1};
         UPDATE launches SET pid = NULL, process_start_time = NULL WHERE lease_epoch = 2;
         UPDATE launches SET boot_id = 'earlier' WHERE lease_epoch = 3;
         UPDATE launches SET tree_gone = 1, state = 'running', ended_at_ms = NULL
          WHERE lease_epoch = 4;",
        me.pid, me.start_time
    ));
    f.pass().await;
    for path in [&found, &not_found] {
        assert!(path.join("a.txt").is_file());
        let reason = f.reason(path).unwrap_or_default();
        assert!(reason.contains("may still run"), "{reason}");
    }
    assert!(!restarted.exists());
    assert!(open.join("a.txt").is_file(), "its end was never recorded");
    assert_eq!(f.reason(&open), None);
}

/// With real processes: the attempt's root leads a process group and has ended; a descendant
/// that carries the attempt's marker still runs in the worktree.
#[cfg(unix)]
#[tokio::test]
async fn a_descendant_of_an_ended_attempt_keeps_it() {
    use std::io::Read;
    use std::os::unix::process::CommandExt;

    use qarig_platform::{AttemptMarker, RecordedLaunch};

    let f = fixture();
    let path = f.worktree(1, 8);
    let marker = AttemptMarker::new(&format!("cleanup-test-{}", std::process::id()), 1);
    let mut root = check(
        std::process::Command::new("sh")
            .args(["-c", "sleep 60 >/dev/null 2>&1 & echo $!; read line"])
            .current_dir(&path)
            .env(qarig_platform::ATTEMPT_MARKER_ENV_VAR, marker.value())
            .process_group(0)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn(),
    );
    let identity = check(qarig_platform::process_identity(root.id()))
        .unwrap_or_else(|| panic!("the root does not run"));
    // Its input closes, and it ends.
    drop(root.stdin.take());
    let mut said = String::new();
    if let Some(mut out) = root.stdout.take() {
        check(out.read_to_string(&mut said));
    }
    check(root.wait());
    let descendant: u32 = check(said.trim().parse());
    let descendant = check(qarig_platform::process_identity(descendant))
        .unwrap_or_else(|| panic!("the descendant does not run"));
    f.sql(&format!(
        "UPDATE launches SET tree_gone = 0, pid = {}, process_start_time = {}, marker = '{}'",
        identity.pid,
        identity.start_time,
        marker.value()
    ));
    let recorded = RecordedLaunch {
        root: Some(identity),
        boot_id: boot_id(),
        marker,
    };
    assert_eq!(
        qarig_platform::recorded_tree_alive(&recorded, &boot_id()).ok(),
        Some(true)
    );
    f.pass().await;
    assert!(path.join("a.txt").is_file());
    assert!(descendant.is_running());
    // Not by its marker: macOS does not show the environment of the system's own programs.
    let ended = std::process::Command::new("kill")
        .args(["-9", &descendant.pid.to_string()])
        .status();
    assert!(ended.is_ok_and(|status| status.success()));
}

/// Without a time to judge ages by, which is how every run begins, nothing goes, and what was
/// found before stays noted.
#[tokio::test]
async fn nothing_goes_for_its_age_on_one_look() {
    let f = fixture();
    let clean = f.worktree(1, 1000);
    let changed = f.worktree(2, 1000);
    let job_dir = f.job_dir(3, 1000, SAVED, "exited");
    f.sql("UPDATE worktrees SET kept_reason = 'as before' WHERE lease_epoch = 2");
    pass(&f.ctx, &f.executor, None).await;
    assert!(clean.is_dir() && changed.is_dir() && job_dir.is_dir());
    assert_eq!(f.reason(&changed).as_deref(), Some("as before"));
}

/// A disk mounted in it, as the operating system tells them apart by their device.
#[test]
fn a_mounted_disk_is_a_foreign_place() {
    let dir = check(tempfile::tempdir());
    let mounted = dir.path().join("out").join("disk");
    check(std::fs::create_dir_all(mounted.join("deep")));
    let device = |path: &Path| Ok(if path.starts_with(&mounted) { 2 } else { 1 });
    assert_eq!(
        check(foreign_place(dir.path(), device)),
        Some(("another disk", mounted.clone()))
    );
    assert_eq!(check(foreign_place(dir.path(), device_of)), None);
}

/// The tests hold nothing open in their directory, which would leave it behind.
#[tokio::test]
async fn the_fixture_leaves_nothing_behind() {
    let f = fixture();
    f.worktree(1, 8);
    f.pass().await;
    let Fixture { dir, .. } = f;
    let path = dir.path().to_path_buf();
    check(dir.close());
    assert!(!path.exists());
}

/// A link where the worktree was leads elsewhere; nothing there is touched.
#[tokio::test]
async fn a_link_in_its_place_is_not_followed() {
    let f = fixture();
    let path = f.worktree(1, 8);
    let elsewhere = f.root.with_file_name("elsewhere");
    check(std::fs::rename(&path, &elsewhere));
    link_dir(&elsewhere, &path);
    f.pass().await;
    assert!(elsewhere.join("a.txt").is_file());
    let reason = f.reason(&path).unwrap_or_default();
    assert!(reason.contains("is not a directory"), "{reason}");
}

/// Windows does not rename a directory while a program has something in it open. Then
/// nothing of it is lost, and it goes once the program has ended.
#[cfg(windows)]
#[tokio::test]
async fn a_worktree_a_program_uses_is_not_removed() {
    let f = fixture();
    let path = f.worktree(1, 8);
    let before = snapshot(&path);
    let open = check(std::fs::File::open(path.join("a.txt")));
    f.pass().await;
    assert_eq!(snapshot(&path), before);
    let reason = f.reason(&path).unwrap_or_default();
    assert!(reason.contains("in use"), "{reason}");
    drop(open);
    f.pass().await;
    assert!(!path.exists());
}

/// A removal that was interrupted goes on, wherever it was.
#[tokio::test]
async fn an_interrupted_removal_goes_on() {
    let f = fixture();
    let removing = "UPDATE worktrees SET state = 'removing', removing_at_ms = 5 WHERE lease_epoch";
    // Renamed and partly deleted.
    let renamed = f.worktree(1, 8);
    check(std::fs::rename(&renamed, removed_form(&renamed)));
    check(std::fs::remove_file(removed_form(&renamed).join(".git")));
    f.sql(&format!("{removing} = 1"));
    // Marked only: used since, so it is examined again.
    let marked = f.worktree(2, 8);
    write(marked.join("new.txt"), "n");
    f.sql(&format!("{removing} = 2"));
    // Deleted already.
    let deleted = f.worktree(3, 8);
    check(std::fs::remove_dir_all(&deleted));
    f.sql(&format!("{removing} = 3"));

    f.pass().await;
    assert!(!removed_form(&renamed).exists());
    assert!(!f.recorded(&renamed) && !f.known_to_git(&renamed));
    assert!(!f.recorded(&deleted) && !f.known_to_git(&deleted));
    assert!(marked.join("new.txt").is_file());
    f.pass().await;
    let reason = f.reason(&marked).unwrap_or_default();
    assert!(reason.contains("untracked"), "{reason}");
    assert!(marked.join("new.txt").is_file());
}

/// One the owner removed is forgotten, unless its whole root is away with its disk.
#[tokio::test]
async fn a_worktree_that_is_gone_is_forgotten_only_while_its_root_is_there() {
    let f = fixture();
    let gone = f.worktree(1, 8);
    check(std::fs::remove_dir_all(&gone));
    let half = f.worktree(2, 8);
    check(std::fs::rename(&half, removed_form(&half)));
    f.sql("UPDATE worktrees SET state = 'removing', removing_at_ms = 5 WHERE lease_epoch = 2");
    let away = f.root.with_file_name("root-away");
    check(std::fs::rename(&f.root, &away));
    f.pass().await;
    assert!(f.recorded(&gone) && f.recorded(&half));
    // The empty directory a disk is mounted at.
    check(std::fs::create_dir(&f.root));
    f.pass().await;
    assert!(f.recorded(&gone) && f.recorded(&half));
    check(std::fs::remove_dir(&f.root));
    check(std::fs::rename(&away, &f.root));
    f.pass().await;
    assert!(!f.recorded(&gone));
    assert!(!f.recorded(&half) && !removed_form(&half).exists());
}

// ---- job directories ----

impl Fixture {
    /// A job directory whose attempt ended `days` ago, with the states of its files.
    fn job_dir(&self, epoch: i64, days: i64, states: [&str; 3], process_end: &str) -> PathBuf {
        let path = self
            .ctx
            .data_dir
            .join("jobs")
            .join(format!("{epoch}-1-{epoch}"));
        write(path.join("protocol.ndjson"), "{}\n");
        check(self.ctx.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO job_dirs (path, lease_epoch, job, attempt, created_at_ms,
                                       raw_output_state, transcript_state, otel_state)
                 VALUES (?1, ?2, ?2, 1, 1, ?3, ?4, ?5)",
                params![
                    path.to_string_lossy(),
                    epoch,
                    states[0],
                    states[1],
                    states[2]
                ],
            )?;
            conn.execute(
                "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state, boot_id,
                                       marker, accepted_at_ms, ended_at_ms, outcome, process_end)
                 VALUES (?1, ?1, 1, 't', 'codex', 'ended', 'b', 'm', 1, ?2, 'completed', ?3)",
                params![epoch, self.now - days * DAY_MS, process_end],
            )
        }));
        path
    }

    /// The jobs notices were sent about, with their text.
    fn notices(&self) -> Vec<(i64, String)> {
        check(self.ctx.store.with_conn(|conn| {
            conn.prepare("SELECT event_json FROM outbox WHERE kind = 'notice' ORDER BY seq")?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        }))
        .iter()
        .filter_map(|json| {
            let event: Value = serde_json::from_str(json).ok()?;
            Some((
                event["job"].as_i64()?,
                event["message"].as_str()?.to_owned(),
            ))
        })
        .collect()
    }
}

const SAVED: [&str; 3] = ["uploaded", "nothing", "uploaded"];

#[tokio::test]
async fn job_directories_go_once_their_files_are_saved_or_after_two_weeks() {
    let f = fixture();
    let saved = f.job_dir(1, 8, SAVED, "exited");
    let young = f.job_dir(2, 6, SAVED, "exited");
    let mut unsaved = Vec::new();
    for (epoch, states) in [
        (3, ["pending", "nothing", "uploaded"]),
        (4, ["uploaded", "pending", "uploaded"]),
        (5, ["uploaded", "nothing", "pending"]),
    ] {
        unsaved.push(f.job_dir(epoch, 13, states, "exited"));
    }
    let given_up = f.job_dir(6, 15, ["pending", "uploaded", "nothing"], "unknown");
    let never_started = f.job_dir(7, 0, ["pending"; 3], "not_started");
    // Never accepted, and recorded elsewhere than in `jobs/`.
    let rejected = f.job_dir(8, 0, ["pending"; 3], "exited");
    let elsewhere = f.job_dir(9, 100, SAVED, "exited");
    let moved = f.root.join("9-1-9");
    check(std::fs::rename(&elsewhere, &moved));
    f.sql(&format!(
        "DELETE FROM launches WHERE lease_epoch = 8;
         UPDATE job_dirs SET path = '{}' WHERE lease_epoch = 9;",
        moved.to_string_lossy()
    ));
    f.pass().await;
    for gone in [&saved, &given_up, &never_started, &rejected] {
        assert!(!gone.exists(), "{}", gone.display());
    }
    assert!(young.is_dir());
    assert!(moved.is_dir(), "only directories in `jobs/` are removed");
    for (path, what) in unsaved
        .iter()
        .zip(["raw output", "transcript", "telemetry"])
    {
        assert!(path.is_dir(), "{what} was not saved");
    }
    let notices = f.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0, 6);
    assert!(notices[0].1.contains("lost: raw output"), "{notices:?}");
    // Said once.
    f.pass().await;
    assert_eq!(f.notices().len(), 1);
}

#[tokio::test]
async fn longer_and_endless_times_for_job_directories_hold() {
    let f = fixture_with(|config| config.node.keep_job_dirs_days = 30);
    let saved = f.job_dir(1, 29, SAVED, "exited");
    let unsaved = f.job_dir(2, 29, ["pending"; 3], "exited");
    let old = f.job_dir(3, 31, ["pending"; 3], "exited");
    f.pass().await;
    assert!(saved.is_dir() && unsaved.is_dir() && !old.exists());

    let f = fixture_with(|config| config.node.keep_job_dirs_days = 0);
    let kept = f.job_dir(1, 1000, SAVED, "exited");
    f.pass().await;
    assert!(kept.is_dir());
}

/// Removing one at once is only for attempts whose agent never started, whoever asks for it.
#[tokio::test]
async fn a_job_directory_of_a_started_attempt_is_never_discarded() {
    let f = fixture();
    let started = f.job_dir(1, 1000, SAVED, "exited");
    let not_started = f.job_dir(2, 0, ["pending"; 3], "not_started");
    for epoch in [1, 2] {
        discard_job_dir(&f.ctx, &f.executor, LeaseEpoch::new(epoch)).await;
    }
    assert!(started.is_dir());
    assert!(!not_started.exists());
}

/// Not while its files are being uploaded.
#[tokio::test]
async fn a_job_directory_being_collected_stays() {
    let f = fixture();
    let path = f.job_dir(1, 20, ["pending"; 3], "exited");
    let collecting = f.executor.begin_collect(LeaseEpoch::new(1), &[]);
    assert!(collecting.is_some());
    f.pass().await;
    assert!(path.is_dir());
    drop(collecting);
    f.pass().await;
    assert!(!path.exists());
}

#[test]
fn a_database_that_is_missing_or_older_lists_nothing() {
    let dir = check(tempfile::tempdir());
    assert_eq!(check(kept_worktrees(dir.path())), []);
    let conn = check(rusqlite::Connection::open(
        dir.path().join(db::DB_FILE_NAME),
    ));
    check(conn.pragma_update(None, "user_version", 2));
    assert_eq!(check(kept_worktrees(dir.path())), []);
}
