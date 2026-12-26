//! Jobs that name a repository: their worktrees are created from real git repositories in
//! temporary directories, and nothing is left of those no agent used.

use qarig_protocol::config::{RepoDef, ResourceDef};
use qarig_protocol::ids::RepoName;

use super::*;
use crate::testgit::{TestGit, TestRepo};
use crate::worktree::{self, State};

fn to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

struct Fixture {
    h: Harness,
    git: TestGit,
    repo: TestRepo,
    root: PathBuf,
}

fn fixture_with(runtime: FakeRuntime, configure: impl FnOnce(&mut NodeConfig)) -> Fixture {
    let mut checkout = PathBuf::new();
    let h = harness_with(runtime, |config| {
        // The harness directory: `work` is its only workspace root.
        let base = config.policy.workspace_roots[0].with_file_name("");
        checkout = base.join("app");
        config.repos.insert(
            RepoName::new("app"),
            RepoDef {
                path: checkout.clone(),
            },
        );
        config.node.worktree_root = Some(base.join("wt"));
        configure(config);
    });
    let base = h.work.with_file_name("");
    let git = TestGit::new(&base);
    let repo = git.repository();
    assert_eq!(repo.app, checkout);
    Fixture {
        root: h.ctx.worktrees.root.clone(),
        h,
        git,
        repo,
    }
}

fn fixture(script: Script) -> Fixture {
    fixture_with(FakeRuntime::new(script), |_| {})
}

impl Fixture {
    fn job(&self, job: u64, git_ref: Option<&str>) -> StartJob {
        StartJob {
            workspace: WorkspaceSpec::GitWorktree {
                repo: RepoName::new("app"),
                git_ref: git_ref.map(str::to_owned),
            },
            ..self.h.start_job(job, job)
        }
    }

    async fn run(&self, command: &StartJob) {
        self.h.send(command).await;
        self.h.settle().await;
    }

    /// The names in the worktree root.
    fn directories(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.root)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| name != worktree::ROOT_MARKER)
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Nothing is left of any worktree: no directory, no record, none in git.
    fn assert_no_worktree(&self) {
        assert_eq!(self.directories(), Vec::<String>::new());
        assert_eq!(
            worktree::all(&self.h.ctx.store).unwrap_or_else(|e| panic!("{e}")),
            []
        );
        let list = self
            .git
            .run(&self.repo.app, &["worktree", "list", "--porcelain"]);
        assert_eq!(list.matches("worktree ").count(), 1, "{list}");
        let records = self.repo.app.join(".git").join("worktrees");
        let left = std::fs::read_dir(records).map_or(0, |entries| entries.count());
        assert_eq!(left, 0, "git still has a record");
    }

    fn rejection(&self) -> (String, String) {
        let rejected = self.h.of_kind("job_rejected");
        let last = rejected.last().unwrap_or_else(|| panic!("not rejected"));
        (
            last["reason"].as_str().unwrap_or_default().to_owned(),
            last["detail"].as_str().unwrap_or_default().to_owned(),
        )
    }
}

fn write_script(path: &Path, text: &str) -> String {
    std::fs::write(path, text).unwrap_or_else(|e| panic!("{e}"));
    path.to_string_lossy().replace('\\', "/")
}

/// Makes every contact with the remote wait: creates `held`, then waits for ever.
fn hold_the_remote(f: &Fixture) -> PathBuf {
    let base = f.repo.app.with_file_name("");
    let held = base.join("held");
    let script = write_script(
        &base.join("hold.sh"),
        &format!(
            "echo $$ > '{}'\nwhile true; do sleep 0.1; done\n",
            held.to_string_lossy().replace('\\', "/")
        ),
    );
    f.git.run(
        &f.repo.app,
        &[
            "config",
            "remote.origin.uploadpack",
            &format!("sh '{script}'"),
        ],
    );
    held
}

#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap_or_else(|e| panic!("{e}"));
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

async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..1500 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what} did not happen");
}

#[tokio::test]
async fn a_branch_is_fetched_and_checked_out_in_a_worktree_of_its_own() {
    let f = fixture(Script::Complete);
    // The owner has work of their own in the checkout.
    std::fs::write(f.repo.app.join("a.txt"), "mine\n").unwrap_or_else(|e| panic!("{e}"));
    let hooks = f.repo.app.join(".git").join("hooks");
    let hook_ran = f.repo.app.with_file_name("hook-ran");
    std::fs::create_dir_all(&hooks).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(
        hooks.join("post-checkout"),
        format!(
            "#!/bin/sh\necho ran > '{}'\n",
            hook_ran.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            hooks.join("post-checkout"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    f.run(&f.job(7, Some("feature/x"))).await;
    assert_eq!(f.directories(), ["app-7-7"]);
    let dir = f.root.join("app-7-7");
    let started = &f.h.of_kind("job_started")[0];
    assert_eq!(started["commit"], f.repo.feature.as_str());
    let reported = PathBuf::from(started["workingDirectory"].as_str().unwrap_or_default());
    assert_eq!(
        qarig_platform::paths::resolve(&reported).ok(),
        qarig_platform::paths::resolve(&dir).ok()
    );
    assert_eq!(f.git.run(&dir, &["rev-parse", "HEAD"]), f.repo.feature);
    // On no branch.
    assert_eq!(
        f.git.run(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );
    assert_eq!(f.git.run(&dir, &["status", "--porcelain"]), "");
    let git_dir = f.repo.app.join(".git").join("worktrees").join("app-7-7");
    assert!(git_dir.join("HEAD").is_file());
    assert!(!hook_ran.exists(), "a hook ran");
    let rows = worktree::all(&f.h.ctx.store).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].state, rows[0].used), (State::Ready, true));

    // The checkout is as it was.
    assert_eq!(
        std::fs::read_to_string(f.repo.app.join("a.txt"))
            .ok()
            .as_deref(),
        Some("mine\n")
    );
    assert_eq!(
        f.git
            .run(&f.repo.app, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
}

#[tokio::test]
async fn a_ref_is_a_branch_a_tag_or_a_commit_and_the_default_branch_without_one() {
    let f = fixture(Script::Complete);
    // A clone that did not note the remote's default branch, and a stale local copy of a
    // branch that has moved on.
    f.git
        .run(&f.repo.app, &["remote", "set-head", "origin", "--delete"]);
    f.git.run(&f.repo.seed, &["switch", "--quiet", "main"]);
    let main = f.git.commit(&f.repo.seed, "later.txt", "l\n");
    f.git
        .run(&f.repo.seed, &["push", "--quiet", "origin", "main"]);
    // A tag of the same name that means something else here stays as it is.
    f.git.run(&f.repo.app, &["tag", "v1", "HEAD"]);
    let abbreviated = f.repo.feature[..10].to_owned();
    let expected = [
        (None, &main),
        (Some("main"), &main),
        (Some("v1"), &f.repo.tagged),
        (Some(f.repo.main.as_str()), &f.repo.main),
        (Some(abbreviated.as_str()), &f.repo.feature),
    ];
    for (job, (git_ref, commit)) in (1..).zip(expected) {
        f.run(&f.job(job, git_ref)).await;
        let started = f.h.of_kind("job_started");
        let last = started
            .last()
            .unwrap_or_else(|| panic!("{git_ref:?}: {:?}", f.h.of_kind("job_rejected")));
        assert_eq!(
            last["job"],
            job,
            "{git_ref:?}: {:?}",
            f.h.of_kind("job_rejected")
        );
        assert_eq!(last["commit"], commit.as_str(), "{git_ref:?}");
    }
    assert_eq!(f.git.run(&f.repo.app, &["rev-parse", "v1"]), f.repo.main);
}

/// The owner may have configured the checkout as a mirror, or fetch some branches straight
/// into their own. The node's fetches change neither the owner's branches nor their tags.
#[tokio::test]
async fn fetching_leaves_the_owners_branches_alone() {
    let f = fixture(Script::Complete);
    f.git.run(
        &f.repo.app,
        &["config", "remote.origin.fetch", "+refs/*:refs/*"],
    );
    f.git
        .run(&f.repo.app, &["switch", "--quiet", "-c", "mine", "main"]);
    let mine = f.git.commit(&f.repo.app, "mine.txt", "m\n");
    for name in ["main", "feature/x"] {
        f.git.run(&f.repo.app, &["branch", "--force", name, "mine"]);
    }
    f.git.run(&f.repo.app, &["tag", "v1", "mine"]);
    let abbreviated = &f.repo.feature[..10];
    // The commits come last: the first of them fetches every branch.
    let refs = [
        None,
        Some("v1"),
        Some(abbreviated),
        Some(f.repo.tagged.as_str()),
    ];
    for (job, git_ref) in (1..).zip(refs) {
        f.run(&f.job(job, git_ref)).await;
        assert_eq!(
            f.h.of_kind("job_finished").len(),
            usize::try_from(job).unwrap_or_default(),
            "{git_ref:?}: {:?}",
            f.h.of_kind("job_rejected")
        );
        for name in ["main", "feature/x", "mine", "v1"] {
            assert_eq!(
                f.git.run(&f.repo.app, &["rev-parse", name]),
                mine,
                "{name} after {git_ref:?}"
            );
        }
    }
}

/// Hooks can also be defined in the configuration, the repository's or the user's.
#[tokio::test]
async fn hooks_of_the_configuration_do_not_run() {
    let f = fixture(Script::Complete);
    let ran = f.repo.app.with_file_name("hook-ran");
    let command = format!("echo x > '{}'", ran.to_string_lossy().replace('\\', "/"));
    let events = [
        "reference-transaction",
        "post-checkout",
        "post-index-change",
    ];
    for name in ["plain", "with a space", "with=sign"] {
        f.git.run(
            &f.repo.app,
            &["config", &format!("hook.{name}.command"), &command],
        );
        for event in events {
            f.git.run(
                &f.repo.app,
                &["config", "--add", &format!("hook.{name}.event"), event],
            );
        }
    }
    f.git.configure(&format!(
        "[hook \"global\"]\n\tcommand = \"{command}\"\n\tevent = reference-transaction\n"
    ));
    f.git.run(&f.repo.app, &["branch", "probe"]);
    let supported = ran.exists();
    let _ = std::fs::remove_file(&ran);
    f.run(&f.job(1, Some("feature/x"))).await;
    f.run(&f.job(2, Some("nothing"))).await;
    assert_eq!(f.h.of_kind("job_finished").len(), 1);
    assert!(!ran.exists(), "a hook ran");
    if !supported {
        eprintln!("this git knows no hooks in its configuration");
    }
}

/// A root that lost its marker while worktrees are recorded there is most likely the empty
/// directory its disk is mounted at.
#[tokio::test]
async fn nothing_is_created_while_the_roots_disk_is_away() {
    let f = fixture(Script::Complete);
    f.run(&f.job(1, None)).await;
    let away = f.root.with_file_name("root-away");
    // Windows waits for the last process that looked at the worktree (the fingerprint's git).
    until("moving the root", || {
        std::fs::rename(&f.root, &away).is_ok()
    })
    .await;
    std::fs::create_dir(&f.root).unwrap_or_else(|e| panic!("{e}"));
    f.run(&f.job(2, None)).await;
    let (reason, detail) = f.rejection();
    assert_eq!(reason, "repo_unavailable", "{detail}");
    assert!(detail.contains("mounted"), "{detail}");
    assert_eq!(f.directories(), Vec::<String>::new());
    std::fs::remove_dir(&f.root).unwrap_or_else(|e| panic!("{e}"));
    std::fs::rename(&away, &f.root).unwrap_or_else(|e| panic!("{e}"));
    f.run(&f.job(3, None)).await;
    assert_eq!(f.h.of_kind("job_finished").len(), 2);
}

#[tokio::test]
async fn a_wrong_ref_is_lasting_and_an_unreachable_remote_is_not() {
    let f = fixture(Script::Complete);
    // A branch that is gone on the remote; the checkout still has its last state.
    f.git.run(&f.repo.app, &["fetch", "--quiet"]);
    f.git
        .run(&f.repo.seed, &["push", "--quiet", "origin", ":feature/x"]);
    for (job, wrong) in (1..).zip([
        "feature/x",
        "nothing",
        "--upload-pack=touch x",
        "a..b",
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        "origin/main",
    ]) {
        f.run(&f.job(job, Some(wrong))).await;
        let (reason, detail) = f.rejection();
        assert_eq!(reason, "workspace_unavailable", "{wrong}: {detail}");
        assert!(detail.contains(wrong), "{detail}");
        f.assert_no_worktree();
    }
    let missing = StartJob {
        workspace: WorkspaceSpec::GitWorktree {
            repo: RepoName::new("other"),
            git_ref: None,
        },
        ..f.h.start_job(10, 10)
    };
    f.run(&missing).await;
    assert_eq!(f.rejection().0, "workspace_unavailable");

    let gone = f.repo.app.with_file_name("gone.git");
    f.git.run(
        &f.repo.app,
        &["remote", "set-url", "origin", &gone.to_string_lossy()],
    );
    f.run(&f.job(11, Some("main"))).await;
    let (reason, detail) = f.rejection();
    assert_eq!(reason, "repo_unavailable", "{detail}");
    f.assert_no_worktree();
    assert!(f.h.of_kind("job_accepted").is_empty());
    // Nothing of the attempts' job directories either.
    let jobs = f.h.ctx.data_dir.join(JobDir::JOBS_DIR_NAME);
    assert_eq!(std::fs::read_dir(jobs).map_or(0, |d| d.count()), 0);
}

#[tokio::test]
async fn a_directory_the_node_did_not_create_is_refused_and_stays() {
    let f = fixture(Script::Complete);
    let theirs = f.root.join("app-3-3");
    std::fs::create_dir_all(&theirs).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(theirs.join("notes"), "mine").unwrap_or_else(|e| panic!("{e}"));
    f.run(&f.job(3, None)).await;
    let (reason, detail) = f.rejection();
    assert_eq!(reason, "workspace_unavailable", "{detail}");
    assert!(detail.contains("did not create"), "{detail}");
    assert!(theirs.join("notes").is_file());
}

#[tokio::test]
async fn a_stop_while_fetching_ends_git_and_leaves_nothing() {
    let f = fixture(Script::Complete);
    let held = hold_the_remote(&f);
    f.h.send(&f.job(1, None)).await;
    until("fetching", || held.exists()).await;
    let git: (u32, i64) =
        f.h.ctx
            .store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT git_pid, git_start_time FROM worktrees WHERE state = 'creating'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .unwrap_or_else(|e| panic!("{e}"));
    let git = qarig_platform::ProcessIdentity {
        pid: git.0,
        start_time: u64::try_from(git.1).unwrap_or_default(),
    };
    assert!(git.is_running());
    f.h.executor.stop_job(&stop(1, 1)).await;
    f.h.settle().await;
    assert!(!git.is_running());
    assert_eq!(f.h.kinds(), ["job_finished"]);
    assert_eq!(f.h.of_kind("job_finished")[0]["outcome"], "stopped");
    f.assert_no_worktree();
}

#[tokio::test]
async fn a_stop_while_checking_out_leaves_nothing() {
    let f = fixture(Script::Complete);
    let base = f.repo.app.with_file_name("");
    let held = base.join("held");
    let script = write_script(
        &base.join("smudge.sh"),
        &format!(
            "echo x > '{}'\nwhile true; do sleep 0.1; done\n",
            held.to_string_lossy().replace('\\', "/")
        ),
    );
    f.git.run(
        &f.repo.app,
        &["config", "filter.hold.smudge", &format!("sh '{script}'")],
    );
    f.git.run(&f.repo.seed, &["switch", "--quiet", "main"]);
    f.git.commit(&f.repo.seed, "z.held", "z\n");
    f.git
        .commit(&f.repo.seed, ".gitattributes", "*.held filter=hold\n");
    f.git
        .run(&f.repo.seed, &["push", "--quiet", "origin", "main"]);
    f.h.send(&f.job(1, None)).await;
    until("checking out", || held.exists()).await;
    assert_eq!(f.directories(), ["app-1-1"]);
    f.h.executor.stop_job(&stop(1, 1)).await;
    f.h.settle().await;
    f.assert_no_worktree();
}

/// What a crash leaves is removed when the hub sends the attempt again, also when git had
/// locked the half-made worktree or had not noted yet where it is.
#[tokio::test]
async fn an_unfinished_worktree_is_replaced_when_the_attempt_is_sent_again() {
    let f = fixture(Script::Complete);
    let record = f.repo.app.join(".git").join("worktrees");
    for (job, noted) in [(1, true), (2, false)] {
        let name = format!("app-{job}-{job}");
        std::fs::create_dir_all(&f.root).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(f.root.join(worktree::ROOT_MARKER), "").unwrap_or_else(|e| panic!("{e}"));
        let path = qarig_platform::paths::resolve(&f.root)
            .map(|root| qarig_platform::paths::plain(&root).join(&name))
            .unwrap_or_else(|e| panic!("{e}"));
        let shown = path.to_string_lossy().into_owned();
        f.git.run(
            &f.repo.app,
            &["worktree", "add", "--quiet", "--detach", &shown, "main"],
        );
        f.git.run(&f.repo.app, &["worktree", "lock", &shown]);
        std::fs::write(path.join("half"), "x").unwrap_or_else(|e| panic!("{e}"));
        if !noted {
            std::fs::remove_file(record.join(&name).join("gitdir"))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        f.h.ctx
            .store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worktrees (path, repo, lease_epoch, boot_id, state, created_at_ms)
                     VALUES (?1, 'app', ?2, 'boot-1', 'creating', 1)",
                    params![shown, to_i64(job)],
                )
            })
            .unwrap_or_else(|e| panic!("{e}"));
        f.run(&f.job(job, None)).await;
        assert_eq!(
            f.h.of_kind("job_finished").len(),
            usize::try_from(job).unwrap_or_default(),
            "{:?}",
            f.h.of_kind("job_rejected")
        );
        assert!(path.join("a.txt").is_file());
        assert!(!path.join("half").exists());
        assert!(!record.join(format!("{name}1")).exists());
    }
    assert_eq!(f.directories(), ["app-1-1", "app-2-2"]);
}

#[tokio::test]
async fn a_worktree_is_removed_when_its_attempt_is_rejected_after_all() {
    let f = fixture_with(FakeRuntime::new(Script::Complete), |config| {
        config.resources.insert(
            ResourceName::new("phone"),
            ResourceDef {
                description: None,
                probe: None,
                pre_use: Some(vec!["no-such-program".into()]),
                probe_timeout_s: 5,
                desktop: None,
            },
        );
    });
    let mut command = f.job(1, None);
    command.resources = vec![ResourceName::new("phone")];
    f.run(&command).await;
    assert_eq!(f.rejection().0, "resource_busy");
    f.assert_no_worktree();
}

#[tokio::test]
async fn attempts_for_one_repository_are_prepared_one_after_the_other() {
    let f = fixture(Script::Complete);
    f.h.send(&f.job(1, Some("feature/x"))).await;
    f.h.send(&f.job(2, None)).await;
    f.h.settle().await;
    assert_eq!(f.h.of_kind("job_finished").len(), 2, "{:?}", f.h.events());
    assert_eq!(f.directories(), ["app-1-1", "app-2-2"]);
}

#[tokio::test]
async fn a_job_can_run_in_the_checkout_itself_or_in_an_earlier_jobs_worktree() {
    // The default place, in the node's own data directory.
    let f = fixture_with(FakeRuntime::new(Script::Complete), |config| {
        config.node.worktree_root = None;
    });
    f.run(&f.job(1, None)).await;
    assert_eq!(f.directories(), ["app-1-1"]);
    let in_checkout = StartJob {
        workspace: WorkspaceSpec::Repository {
            repo: RepoName::new("app"),
        },
        ..f.h.start_job(2, 2)
    };
    f.run(&in_checkout).await;
    let started = f.h.of_kind("job_started");
    assert_eq!(started[1]["job"], 2, "{:?}", f.h.of_kind("job_rejected"));
    assert!(started[1]["commit"].is_null());

    let directory = |job: u64, path: PathBuf| StartJob {
        workspace: WorkspaceSpec::Directory {
            path: path.to_string_lossy().into_owned(),
        },
        ..f.h.start_job(job, job)
    };
    f.run(&directory(3, f.root.join("app-1-1"))).await;
    assert_eq!(
        f.h.of_kind("job_started")[2]["workingDirectory"],
        started[0]["workingDirectory"]
    );
    // Not beside the worktrees, in one that is gone, or in one that is not finished.
    let started = f.h.of_kind("job_started").len();
    f.run(&directory(4, f.h.ctx.data_dir.clone())).await;
    assert_eq!(f.rejection().0, "policy_denied");
    f.run(&directory(5, f.root.clone())).await;
    assert_eq!(f.rejection().0, "policy_denied");
    f.run(&directory(6, f.root.join("app-9-9"))).await;
    assert_eq!(f.rejection().0, "workspace_unavailable");
    f.h.ctx
        .store
        .with_conn(|conn| {
            conn.execute(
                "UPDATE worktrees SET state = 'removing', removing_at_ms = 1",
                [],
            )
        })
        .unwrap_or_else(|e| panic!("{e}"));
    f.run(&directory(7, f.root.join("app-1-1"))).await;
    assert_eq!(f.rejection().0, "workspace_unavailable");
    assert_eq!(f.h.of_kind("job_started").len(), started);
}

/// A later job in an earlier job's worktree does not take the repository that job's agent made
/// of it for the owner's.
#[tokio::test]
async fn a_worktree_led_elsewhere_has_no_repository() {
    let f = fixture(Script::Complete);
    f.run(&f.job(1, None)).await;
    let tree = f.root.join("app-1-1");
    let later = StartJob {
        workspace: WorkspaceSpec::Directory {
            path: tree.to_string_lossy().into_owned(),
        },
        ..f.h.start_job(2, 2)
    };
    let state = async || {
        let place = f.h.executor.place(&later, &tree).await;
        crate::fprint::git_state(&place, true).await
    };
    let own = state().await.unwrap_or_else(|| panic!("no git state"));
    assert_eq!(own["commit"], f.repo.main.as_str());
    let seed = f.repo.seed.join(".git");
    std::fs::write(tree.join(".git"), format!("gitdir: {}", seed.display()))
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(state().await, None);
}

/// A worktree stays while a later job works in it, however long ago the job it was made for
/// ended, and its age counts from the last one.
#[tokio::test]
async fn a_worktree_in_use_is_not_removed() {
    const DAY: i64 = 24 * 3600 * 1000;
    // The owner may spell the worktree root in another way than the system resolves it: through
    // a link here, or with a short name on Windows.
    let f = fixture_with(FakeRuntime::new(Script::Hang), |config| {
        let root = config.node.worktree_root.take().unwrap_or_default();
        let link = root.with_file_name("wt-link");
        std::fs::create_dir_all(&root).unwrap_or_else(|e| panic!("{e}"));
        link_dir(&root, &link);
        config.node.worktree_root = Some(link);
    });
    f.h.send(&f.job(1, None)).await;
    // Fetching takes longer than other preparations.
    until("the first job", || {
        f.h.executor
            .running()
            .iter()
            .any(|r| r.phase == AttemptPhase::Running)
    })
    .await;
    let pass = |days: i64| {
        let (ctx, executor) = (f.h.ctx.clone(), f.h.executor.clone());
        async move { cleanup::pass(&ctx, &executor, Some(now_ms() + days * DAY)).await }
    };
    pass(100).await;
    assert_eq!(f.directories(), ["app-1-1"], "its own job runs");
    f.h.executor.stop_job(&stop(1, 1)).await;
    f.h.settle().await;
    let ended = |epoch: i64, at: i64| {
        f.h.ctx
            .store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE launches SET ended_at_ms = ?1 WHERE lease_epoch = ?2",
                    [at, epoch],
                )
            })
            .unwrap_or_else(|e| panic!("{e}"))
    };
    ended(1, now_ms() - 50 * DAY);
    // As the node recorded it, which is how it compares paths.
    let worktree = worktree::all(&f.h.ctx.store).unwrap_or_else(|e| panic!("{e}"))[0]
        .path
        .clone();
    assert_ne!(worktree, f.root.join("app-1-1"));

    // Only prepared so far: known by its working directory, not by a launch record.
    let later = StartJob {
        workspace: WorkspaceSpec::Directory {
            path: f.root.join("app-1-1").to_string_lossy().into_owned(),
        },
        ..f.h.start_job(2, 2)
    };
    let gate = Arc::new(Notify::new());
    let mut runtime = FakeRuntime::new(Script::Hang);
    runtime.gate = Some(gate.clone());
    let mut ctx_config = f.h.ctx.config.clone();
    ctx_config.node.max_parallel = 2;
    let mut runtimes = RuntimeRegistry::new();
    runtimes.register(Arc::new(runtime));
    let url = url::Url::parse("ws://127.0.0.1:9/v1/node").unwrap_or_else(|e| panic!("{e}"));
    let mut ctx = Context::new(
        f.h.ctx.store.clone(),
        f.h.ctx.events.clone(),
        ctx_config,
        f.h.ctx.data_dir.clone(),
        runtimes,
        BlobClient::new(&url),
    );
    ctx.worktrees.git = f.git.runner();
    let ctx = Arc::new(ctx);
    let executor = Executor::new(ctx.clone());
    let raw = serde_json::to_value(&later).unwrap_or_else(|e| panic!("{e}"));
    executor.start_job(&raw);
    until("preparing", || executor.uses(&worktree)).await;
    cleanup::pass(&ctx, &executor, Some(now_ms())).await;
    assert_eq!(f.directories(), ["app-1-1"], "a job is about to use it");
    gate.notify_one();
    until("running", || {
        executor
            .running()
            .iter()
            .any(|r| r.lease_epoch.get() == 2 && r.phase == AttemptPhase::Running)
    })
    .await;
    executor.stop_job(&stop(2, 2)).await;
    executor.idle().await;

    // It counts from the later job's end.
    ended(2, now_ms() - 6 * DAY);
    cleanup::pass(&ctx, &executor, Some(now_ms())).await;
    assert_eq!(f.directories(), ["app-1-1"]);
    ended(2, now_ms() - 8 * DAY);
    cleanup::pass(&ctx, &executor, Some(now_ms())).await;
    f.assert_no_worktree();
    // Launch records stay: the attempts never run again.
    assert!(matches!(
        ctx.store.launch(LeaseEpoch::new(1)),
        Ok(Some(row)) if row.state == "ended"
    ));
}
