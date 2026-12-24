//! Jobs that name a repository, end to end: a node killed hard while it prepares a job's
//! worktree prepares it again after it restarted, the job runs to its end in it, and nothing
//! else is left (ADR 0025). With real git in temporary directories, isolated from the user's
//! configuration.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use colonyctl_platform::ProcessIdentity;
use colonyctl_protocol::config::{RepoDef, ResourceDef};
use colonyctl_protocol::ids::{RepoName, ResourceName};
use colonyctl_testkit::{
    NodeProcess, TEST_AGENT, TestCluster, TestResult, eventually, fake_codex, hub_config,
    node_config, test_node,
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
        let base = colonyctl_platform::paths::plain(&base);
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

        let mut node = node_config(&fixture.cluster.workspace());
        node.node.worktree_root = Some(fixture.root.clone());
        node.repos.insert(
            RepoName::new("app"),
            RepoDef {
                path: fixture.app.clone(),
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
                    fixture.held().to_string_lossy().into_owned(),
                    fixture.go().to_string_lossy().into_owned(),
                ]),
                probe_timeout_s: 300,
            },
        );
        std::fs::write(
            fixture.cluster.node_data_dir().join("node.toml"),
            toml::to_string(&node)?,
        )?;
        Ok(fixture)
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

    fn env(&self) -> [(&'static str, &Path); 2] {
        [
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
        let api = self.cluster.api()?;
        let job = api
            .dispatch(
                TEST_AGENT,
                "Test it.",
                Path::new("unused"),
                json!({
                    "workspace": {"kind": "git_worktree", "repo": "app"},
                    "requires": {"resources": resources},
                }),
            )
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
        let view = api
            .job_until_within(job, PATIENCE, |view| view["state"] == "finished")
            .await?;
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
