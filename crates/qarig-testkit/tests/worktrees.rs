//! Jobs that name a repository, end to end: a node killed hard while it prepares a job's
//! worktree prepares it again after it restarted, the job runs to its end in it, and nothing
//! else is left (ADR 0025). With real git in temporary directories, isolated from the user's
//! configuration.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use qarig_platform::ProcessIdentity;
use qarig_protocol::config::{RepoDef, ResourceDef};
use qarig_protocol::ids::{NodeName, RepoName, ResourceName};
use qarig_testkit::{
    NodeProcess, TEST_AGENT, TestCluster, TestResult, eventually, fake_codex, hub_config,
    node_config, test_node, write_fake_codex_script,
};
use serde_json::{Value, json};

/// Long enough for git on a busy machine.
const PATIENCE: Duration = Duration::from_secs(60);

struct Fixture {
    cluster: TestCluster,
    base: PathBuf,
    /// The owner's checkout.
    app: PathBuf,
    /// Where the node creates worktrees.
    root: PathBuf,
    config: PathBuf,
    /// The commit on the remote's `main`, which the checkout has not fetched.
    main: String,
}

/// `path` as a shell script and a TOML file take it.
fn plain(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

impl Fixture {
    /// A hub, a remote repository and a checkout of it that the node knows as `app`.
    /// `prepare` gets the clone the remote's commits come from, before the last push.
    async fn start(prepare: impl FnOnce(&Self, &Path) -> TestResult) -> TestResult<Self> {
        let cluster = TestCluster::start_hub_only(&fake_codex!(), hub_config()?).await?;
        let base = std::fs::canonicalize(cluster.workspace().join(".."))?;
        let base = qarig_platform::paths::plain(&base);
        let config = base.join("gitconfig");
        std::fs::write(
            &config,
            "[user]\n\tname = Test\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n",
        )?;
        let mut fixture = Self {
            app: base.join("app"),
            root: base.join("wt"),
            cluster,
            base: base.clone(),
            config,
            main: String::new(),
        };
        let seed = base.join("seed");
        fixture.git(&base, &["init", "--quiet", "--bare", "o.git"])?;
        fixture.git(&base, &["clone", "--quiet", "o.git", "seed"])?;
        fixture.commit(&seed, "a.txt", "a\n")?;
        fixture.git(&seed, &["push", "--quiet", "origin", "HEAD:main"])?;
        let remote = plain(&base.join("o.git"));
        fixture.git(&base, &["clone", "--quiet", &remote, "app"])?;
        prepare(&fixture, &seed)?;
        fixture.commit(&seed, "b.txt", "b\n")?;
        fixture.main = fixture.git(&seed, &["rev-parse", "HEAD"])?;
        fixture.git(&seed, &["push", "--quiet", "origin", "HEAD:main"])?;

        fixture.configure(
            &fixture.cluster.node_data_dir(),
            &fixture.app,
            &fixture.root,
        )?;
        Ok(fixture)
    }

    /// Writes the `node.toml` of a node with the checkout `app` and the worktree root
    /// `root`.
    fn configure(&self, node_dir: &Path, app: &Path, root: &Path) -> TestResult {
        let mut node = node_config(&self.cluster.workspace());
        node.node.worktree_root = Some(root.to_path_buf());
        node.repos.insert(
            RepoName::new("app"),
            RepoDef {
                path: app.to_path_buf(),
            },
        );
        node.resources.insert(
            ResourceName::new("gate"),
            ResourceDef {
                description: None,
                probe: None,
                pre_use: Some(vec![
                    test_node!().to_string_lossy().into_owned(),
                    "hold".into(),
                    self.held().to_string_lossy().into_owned(),
                    self.go().to_string_lossy().into_owned(),
                ]),
                probe_timeout_s: 300,
                desktop: None,
            },
        );
        std::fs::write(node_dir.join("node.toml"), toml::to_string(&node)?)?;
        Ok(())
    }

    /// Dispatches a job in a worktree of `app`, with `extra` fields in the request.
    async fn dispatch(&self, extra: Value) -> TestResult<u64> {
        let mut request = json!({"workspace": {"kind": "git_worktree", "repo": "app"}});
        if let (Some(request), Some(extra)) = (request.as_object_mut(), extra.as_object()) {
            request.extend(extra.clone());
        }
        self.cluster
            .api()?
            .dispatch(TEST_AGENT, "Test it.", Path::new("unused"), request)
            .await
    }

    async fn finished(&self, job: u64) -> TestResult<Value> {
        self.cluster
            .api()?
            .job_until_within(job, PATIENCE, |view| view["state"] == "finished")
            .await
    }

    /// Moves the end of every attempt the (stopped) node knows back by `days`.
    fn age(&self, days: i64) -> TestResult {
        let db = rusqlite::Connection::open(self.cluster.node_data_dir().join("node.db"))?;
        db.execute(
            "UPDATE launches SET ended_at_ms = ended_at_ms - ?1",
            [days * 24 * 3600 * 1000],
        )?;
        Ok(())
    }

    /// Exists once the preparation is where the test wants it.
    fn held(&self) -> PathBuf {
        self.base.join("held")
    }

    /// Lets the preparation go on.
    fn go(&self) -> PathBuf {
        self.base.join("go")
    }

    /// A shell script that waits at the point under test, then runs `then`.
    fn script(&self, name: &str, before: &str, then: &str) -> TestResult<String> {
        let path = self.base.join(name);
        std::fs::write(
            &path,
            format!(
                "{before}\nif [ ! -e '{go}' ]; then\n  echo x > '{held}'\n  \
                 while [ ! -e '{go}' ]; do sleep 0.1; done\nfi\n{then}\n",
                go = plain(&self.go()),
                held = plain(&self.held()),
            ),
        )?;
        Ok(format!("sh '{}'", plain(&path)))
    }

    fn env(&self) -> [(&'static str, &Path); 3] {
        [
            ("TEST_NODE_CLEANUP_MS", Path::new("300")),
            ("GIT_CONFIG_GLOBAL", self.config.as_path()),
            ("GIT_CONFIG_NOSYSTEM", Path::new("1")),
        ]
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> TestResult<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .envs(self.env())
            .output()?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            return Err(format!("git {args:?}: {error}").into());
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn commit(&self, repo: &Path, file: &str, text: &str) -> TestResult {
        std::fs::write(repo.join(file), text)?;
        self.git(repo, &["add", "--", file])?;
        self.git(repo, &["commit", "--quiet", "-m", file])?;
        Ok(())
    }

    fn spawn_node(&self) -> TestResult<NodeProcess> {
        self.cluster.spawn_node_with(&test_node!(), &self.env())
    }

    /// Dispatches a job, kills the node once the preparation reached the point under test,
    /// starts it again and checks how everything ends.
    async fn survives_a_kill(self, resources: Value) -> TestResult {
        let mut node = self.spawn_node()?;
        self.cluster.node_online().await?;
        let job = self
            .dispatch(json!({"requires": {"resources": resources}}))
            .await?;
        eventually(PATIENCE, || async { self.held().exists().then_some(()) }).await?;
        let db = self.cluster.node_db()?;
        let git: Option<(u32, i64)> =
            db.query_row("SELECT git_pid, git_start_time FROM worktrees", [], |r| {
                let pid: Option<u32> = r.get(0)?;
                let start: Option<i64> = r.get(1)?;
                Ok(pid.zip(start))
            })?;
        drop(db);
        node.kill()?;

        let mut node = self.spawn_node()?;
        // On Unix git outlived the node; the restarted one ended it before it went on.
        if let Some((pid, start_time)) = git {
            let git = ProcessIdentity {
                pid,
                start_time: u64::try_from(start_time)?,
            };
            eventually(Duration::from_secs(10), || async {
                (!git.is_running()).then_some(())
            })
            .await?;
        }
        std::fs::write(self.go(), "")?;
        let view = self.finished(job).await?;
        assert_eq!(view["outcome"], "completed", "{view}");
        // The same attempt: it had never been accepted.
        assert_eq!(view["attempts"], 1, "{view}");
        let dir = PathBuf::from(view["workingDirectory"].as_str().unwrap_or_default());
        assert_eq!(dir.parent(), Some(self.root.as_path()), "{view}");
        assert_eq!(self.git(&dir, &["rev-parse", "HEAD"])?, self.main);
        assert_eq!(self.git(&dir, &["status", "--porcelain"])?, "");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt"))?.trim(), "b");

        // Nothing else is left: no directory, no record, nothing in git.
        let left: Vec<PathBuf> = std::fs::read_dir(&self.root)?
            .map(|entry| entry.map(|e| e.path()))
            .filter(|path| !matches!(path, Ok(path) if path.ends_with(".qarig-worktrees")))
            .collect::<Result<_, _>>()?;
        assert_eq!(left, [dir]);
        let rows: i64 = self.cluster.node_db()?.query_row(
            "SELECT count(*) FROM worktrees WHERE state = 'ready' AND git_pid IS NULL",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(rows, 1);
        let records = std::fs::read_dir(self.app.join(".git").join("worktrees"))?.count();
        assert_eq!(records, 1);
        assert_eq!(self.git(&self.app, &["status", "--porcelain"])?, "");

        node.stop(Duration::from_secs(30))?;
        self.cluster.shutdown().await
    }
}

#[tokio::test]
async fn a_node_killed_while_it_fetches_prepares_the_job_again() -> TestResult {
    let fixture = Fixture::start(|_, _| Ok(())).await?;
    // Lets the first question to the remote (which refs it has) pass and holds the second,
    // the fetch.
    let first = plain(&fixture.base.join("first"));
    let script = fixture.script(
        "upload.sh",
        &format!("if [ ! -e '{first}' ]; then echo x > '{first}'; exec git upload-pack \"$@\"; fi"),
        "exec git upload-pack \"$@\"",
    )?;
    fixture.git(
        &fixture.app,
        &["config", "remote.origin.uploadpack", &script],
    )?;
    fixture.survives_a_kill(json!([])).await
}

#[tokio::test]
async fn a_node_killed_while_it_checks_out_prepares_the_job_again() -> TestResult {
    let fixture = Fixture::start(|fixture, seed| {
        fixture.commit(seed, "z.held", "z\n")?;
        fixture.commit(seed, ".gitattributes", "*.held filter=hold\n")?;
        let script = fixture.script("smudge.sh", "", "cat")?;
        fixture.git(&fixture.app, &["config", "filter.hold.smudge", &script])?;
        Ok(())
    })
    .await?;
    fixture.survives_a_kill(json!([])).await
}

#[tokio::test]
async fn a_node_killed_before_it_accepts_prepares_the_job_again() -> TestResult {
    let fixture = Fixture::start(|_, _| Ok(())).await?;
    fixture.survives_a_kill(json!(["gate"])).await
}

/// Two machines know the repository, each in its own place. A job that names one of them runs
/// there and nowhere else: it waits while that node drains, and ends when it is forgotten.
/// The worktrees of its earlier jobs stay on the machine.
#[tokio::test]
async fn a_job_in_a_repository_runs_on_the_node_it_names() -> TestResult {
    let f = Fixture::start(|_, _| Ok(())).await?;
    let api = f.cluster.api()?;
    let other_dir = f.base.join("other").join("node");
    qarig_platform::create_private_dir(&f.base.join("other"))?;
    qarig_platform::create_private_dir(&other_dir)?;
    let token = f
        .cluster
        .hub()?
        .provision_node(&NodeName::new("other"))
        .await?;
    qarig_platform::write_private_file(&other_dir.join("node-token"), token.expose().as_bytes())?;
    let (app, root) = (f.base.join("app2"), f.base.join("wt2"));
    let remote = plain(&f.base.join("o.git"));
    f.git(&f.base, &["clone", "--quiet", &remote, "app2"])?;
    f.configure(&other_dir, &app, &root)?;

    let mut local = f.spawn_node()?;
    let mut other = NodeProcess::spawn(
        &test_node!(),
        &other_dir,
        &f.cluster.node_url(),
        &fake_codex!(),
        &f.cluster.codex_home(),
        &f.cluster.workspace(),
        &f.env(),
    )?;
    f.cluster.node_online().await?;
    eventually(PATIENCE, || async {
        let nodes = api.get("/api/v1/nodes").await.ok()?;
        let ready = nodes
            .as_array()?
            .iter()
            .all(|n| n["online"] == true && n["acceptsNewWork"] == true);
        ready.then_some(())
    })
    .await?;

    let job = f.dispatch(json!({"node": "other"})).await?;
    let view = f.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(view["node"], "other", "{view}");
    assert_eq!(view["commit"], f.main.as_str(), "{view}");
    let dir = PathBuf::from(view["workingDirectory"].as_str().unwrap_or_default());
    assert_eq!(dir.parent(), Some(root.as_path()), "{view}");
    assert!(!f.root.exists(), "the other machine did nothing");

    // Draining: the job waits for its node although another one could run it.
    let (status, body) = api.post("/api/v1/nodes/other/drain", &json!({})).await?;
    assert_eq!(status, 200, "{body}");
    let waiting = f.dispatch(json!({"node": "other"})).await?;
    api.job_until(waiting, |view| view["waitingFor"]["reason"] == "draining")
        .await?;
    let (status, body) = api.post("/api/v1/nodes/other/resume", &json!({})).await?;
    assert_eq!(status, 200, "{body}");
    let view = f.finished(waiting).await?;
    assert_eq!(
        (&view["outcome"], &view["node"]),
        (&json!("completed"), &json!("other"))
    );

    // Forgotten: nothing else may run it, so it ends; what the node has on disk stays.
    api.post("/api/v1/nodes/other/drain", &json!({})).await?;
    let never = f.dispatch(json!({"node": "other"})).await?;
    let (status, body) = api.post("/api/v1/nodes/other/forget", &json!({})).await?;
    assert_eq!(status, 200, "{body}");
    let view = f.finished(never).await?;
    assert_eq!(view["outcome"], "infra_error", "{view}");
    // The two worktrees and the root's marker.
    assert_eq!(std::fs::read_dir(&root)?.count(), 3);
    assert!(dir.join("b.txt").is_file());

    other.stop(Duration::from_secs(30))?;
    local.stop(Duration::from_secs(30))?;
    f.cluster.shutdown().await
}

/// A job ran and finished after the backup was taken; the restored hub ends it as `lost`.
/// Its worktree belongs to the node, which knows that an agent used it: it stays until it is
/// old enough and holds nothing to lose, like any other.
#[tokio::test]
async fn the_worktree_of_a_job_lost_in_a_restore_stays_until_it_may_go() -> TestResult {
    let mut f = Fixture::start(|_, _| Ok(())).await?;
    let stop = Duration::from_secs(30);
    // The hub knows the node; then the job is queued and the backup taken.
    let mut node = f.spawn_node()?;
    f.cluster.node_online().await?;
    node.stop(stop)?;
    let job = f.dispatch(json!({})).await?;
    f.cluster.stop_hub(true).await?;
    let backup = f.base.join("backup");
    std::fs::create_dir(&backup)?;
    let database = |from: &Path, to: &Path| -> TestResult {
        for name in ["qarig.db", "qarig.db-wal", "qarig.db-shm"] {
            let _ = std::fs::remove_file(to.join(name));
            if from.join(name).exists() {
                std::fs::copy(from.join(name), to.join(name))?;
            }
        }
        Ok(())
    };
    database(&f.cluster.data_dir(), &backup)?;

    f.cluster.start_hub_again().await?;
    let mut node = f.spawn_node()?;
    let view = f.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    let dir = PathBuf::from(view["workingDirectory"].as_str().unwrap_or_default());
    // Everything is acknowledged, so the node will not report the job again.
    eventually(PATIENCE, || async {
        let db = f.cluster.node_db().ok()?;
        let left: i64 = db
            .query_row("SELECT count(*) FROM outbox", [], |r| r.get(0))
            .ok()?;
        (left == 0).then_some(())
    })
    .await?;
    node.stop(stop)?;
    std::fs::write(dir.join("notes.txt"), "what the agent found")?;

    f.cluster.stop_hub(true).await?;
    database(&backup, &f.cluster.data_dir())?;
    f.cluster.start_hub_again().await?;
    let mut node = f.spawn_node()?;
    let view = f.finished(job).await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    // A new job is a new attempt with a worktree of its own.
    let again = f.dispatch(json!({})).await?;
    let view = f.finished(again).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_ne!(view["workingDirectory"], dir.to_string_lossy().as_ref());
    assert!(dir.join("notes.txt").is_file());
    node.stop(stop)?;

    // Old enough, but with a file git does not have.
    f.age(8)?;
    let kept = || async {
        qarig_node::kept_worktrees(&f.cluster.node_data_dir())
            .ok()?
            .into_iter()
            .find(|kept| kept.path == dir)
    };
    let mut node = f.spawn_node()?;
    let reason = eventually(PATIENCE, kept).await?.reason;
    assert!(reason.contains("untracked"), "{reason}");
    assert!(dir.join("notes.txt").is_file());
    node.stop(stop)?;

    std::fs::remove_file(dir.join("notes.txt"))?;
    let mut node = f.spawn_node()?;
    eventually(PATIENCE, || async { (!dir.exists()).then_some(()) }).await?;
    node.stop(stop)?;
    f.cluster.shutdown().await
}

/// Reports of two checks, the first failed, and what the agent leaves behind.
fn first_round() -> Value {
    json!([[
        { "tool": "report_checks", "args": { "results": [{ "id": "A1", "status": "failed", "baseline": "passed", "observation": "signed out" }] } },
        { "tool": "report_checks", "args": { "results": [{ "id": "A2", "status": "passed", "observation": "fine" }] } },
        { "tool": "report_checks", "args": { "results": [{ "id": "X1", "status": "failed", "baseline": "failed", "observation": "odd",
                                            "title": "Found on the way\n\n# Do\tthis  now" }] } },
        { "write": "notes.txt", "text": "left behind" },
        { "final": "A1 fails" }
    ]])
}

fn second_round() -> Value {
    json!([[
        { "tool": "report_checks", "args": { "results": [{ "id": "A1", "status": "passed", "observation": "still signed in" }] } },
        { "final": "fixed" }
    ]])
}

impl Fixture {
    /// A job with two checks that ended, in a worktree of its own.
    async fn first_job(&self) -> TestResult<Value> {
        write_fake_codex_script(&self.cluster.codex_home(), first_round())?;
        let checks = json!([{ "id": "A1", "title": "Signed in" }, { "id": "A2", "title": "Fast" }]);
        let job = self
            .dispatch(json!({ "task": "mr-1", "checks": checks }))
            .await?;
        let view = self.finished(job).await?;
        assert_eq!(view["verdict"], "failed", "{view}");
        Ok(view)
    }

    async fn go_on(&self, job: &Value, more: Value) -> TestResult<(u16, Value)> {
        let mut body = json!({
            "prompt": "The cookie is kept now.",
            "dispatcher": { "kind": "other", "sessionId": null, "turnId": null },
        });
        if let (Some(body), Some(more)) = (body.as_object_mut(), more.as_object()) {
            body.extend(more.clone());
        }
        let path = format!("/api/v1/jobs/{}/continue", job["id"]);
        self.cluster.api()?.post(&path, &body).await
    }

    fn fix(&self) -> TestResult<String> {
        let seed = self.base.join("seed");
        self.commit(&seed, "fix.txt", "fixed\n")?;
        self.git(&seed, &["push", "--quiet", "origin", "HEAD:refs/heads/fix"])?;
        self.git(&seed, &["rev-parse", "HEAD"])
    }
}

/// After a fix the same agent checks again: in its directory, with the fixed version checked
/// out, only what had not passed, and the tokens of the first job are not counted again. A
/// check the first agent made up is its own text and becomes no instruction for the next one.
#[tokio::test]
async fn a_job_goes_on_where_another_stopped() -> TestResult {
    let fixture = Fixture::start(|_, _| Ok(())).await?;
    let mut node = fixture.spawn_node()?;
    fixture.cluster.node_online().await?;
    let first = fixture.first_job().await?;
    let fixed = fixture.fix()?;
    write_fake_codex_script(&fixture.cluster.codex_home(), second_round())?;
    let request = json!({ "ref": "fix", "onlyUnfinished": true, "clientRequestId": "c1" });
    let (status, body) = fixture.go_on(&first, request.clone()).await?;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["task"], "mr-1");
    let (status, repeated) = fixture.go_on(&first, request).await?;
    assert_eq!(
        (status, &repeated["job"]),
        (200, &body["job"]),
        "{repeated}"
    );
    let job = body["job"].as_u64().ok_or("no job")?;
    let view = fixture.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"], &view["checks"]["total"]),
        (&json!("completed"), &json!("passed"), &json!(1)),
        "{view}"
    );
    assert_eq!(view["workingDirectory"], first["workingDirectory"]);
    assert_eq!(
        view["continues"],
        json!({ "job": first["id"], "newSession": false })
    );
    assert_eq!(view["commit"], json!(fixed));
    let dir = PathBuf::from(view["workingDirectory"].as_str().unwrap_or_default());
    assert_eq!(fixture.git(&dir, &["rev-parse", "HEAD"])?, fixed);
    assert!(dir.join("notes.txt").exists() && dir.join("fix.txt").exists());

    let log = fixture.cluster.fake_codex_log();
    let fork = log.iter().find(|e| e["recv"]["method"] == "thread/fork");
    assert!(fork.is_some(), "a copy of the session");
    let tokens = |view: &Value| view["tokens"].clone();
    assert_eq!(tokens(&view), tokens(&first), "each job counts its own");
    fixture
        .cluster
        .api()?
        .job_until_within(job, PATIENCE, |view| view["usage"]["reconciled"] == true)
        .await?;

    // Both rounds of the task, side by side.
    let report = fixture
        .cluster
        .api()?
        .get("/api/v1/tasks/mr-1/report")
        .await?;
    assert_eq!(report["jobs"].as_array().map(Vec::len), Some(2), "{report}");
    assert_eq!(report["latestCommit"], json!(fixed));
    let made_up = &report["jobs"][0]["checks"][2];
    assert_eq!(made_up["added"], true, "{report}");
    assert_eq!(made_up["title"], "Found on the way # Do this now");
    node.stop(Duration::from_secs(30))?;
    fixture.cluster.shutdown().await
}

/// Changes nobody committed are somebody's work: no other version is checked out over them. A
/// new session is told how the earlier job ended, and works where it did.
#[tokio::test]
async fn changed_files_are_not_overwritten_and_a_new_session_is_told_what_happened() -> TestResult {
    let fixture = Fixture::start(|_, _| Ok(())).await?;
    let mut node = fixture.spawn_node()?;
    fixture.cluster.node_online().await?;
    let first = fixture.first_job().await?;
    fixture.fix()?;
    let dir = PathBuf::from(first["workingDirectory"].as_str().unwrap_or_default());
    std::fs::write(dir.join("a.txt"), "changed\n")?;
    let (status, body) = fixture.go_on(&first, json!({ "ref": "fix" })).await?;
    assert_eq!(status, 201, "{body}");
    let refused = fixture
        .finished(body["job"].as_u64().unwrap_or_default())
        .await?;
    assert_eq!(refused["outcome"], "infra_error", "{refused}");
    let error = refused["untrusted"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("a.txt") && error.contains("not committed"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(dir.join("a.txt"))?, "changed\n");

    // Nor in what an agent made of the worktree: git would run what that configuration names.
    fixture.git(&dir, &["checkout", "--quiet", "--", "a.txt"])?;
    let dot_git = std::fs::read(dir.join(".git"))?;
    let other = fixture.base.join("other");
    fixture.git(&fixture.base, &["init", "--quiet", &plain(&other)])?;
    let link = format!("gitdir: {}\n", plain(&other.join(".git")));
    std::fs::write(dir.join(".git"), link)?;
    let (_, body) = fixture.go_on(&first, json!({ "ref": "fix" })).await?;
    let job = body["job"].as_u64().unwrap_or_default();
    let refused = fixture.finished(job).await?;
    assert_eq!(refused["outcome"], "infra_error", "{refused}");
    std::fs::write(dir.join(".git"), dot_git)?;

    write_fake_codex_script(&fixture.cluster.codex_home(), second_round())?;
    let (_, body) = fixture
        .go_on(
            &first,
            json!({ "newSession": true, "onlyUnfinished": true }),
        )
        .await?;
    let view = fixture
        .finished(body["job"].as_u64().unwrap_or_default())
        .await?;
    assert_eq!(view["verdict"], "passed", "{view}");
    assert_eq!(view["workingDirectory"], first["workingDirectory"]);
    let log = fixture.cluster.fake_codex_log();
    assert!(!log.iter().any(|e| e["recv"]["method"] == "thread/fork"));
    let prompt = log
        .iter()
        .rfind(|e| e["recv"]["method"] == "turn/start")
        .and_then(|e| e["recv"]["params"]["input"][0]["text"].as_str())
        .unwrap_or_default();
    for part in [
        "The cookie is kept now.",
        "> - A1 Signed in: failed",
        ">   signed out",
        "> A1 fails",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }

    // What cannot be continued is said at once.
    let (status, body) = fixture
        .go_on(&view, json!({ "onlyUnfinished": true }))
        .await?;
    assert_eq!(status, 409, "{body}");
    let (status, body) = fixture.go_on(&view, json!({ "agent": "judge" })).await?;
    assert_eq!(status, 400, "{body}");
    node.stop(Duration::from_secs(30))?;
    fixture.cluster.shutdown().await
}
