//! Code that is not pushed and files of the dispatching machine, end to end through the real
//! binary: `qarig dispatch --local --file`, `continue --local --file` and the MCP tools, against
//! a hub and a node with `fake-codex` and real git in temporary directories (ADR 0029).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use qarig_protocol::api::mcp::tools;
use qarig_protocol::config::RepoDef;
use qarig_protocol::ids::RepoName;
use qarig_testkit::{
    NodeProcess, TEST_AGENT, TestCluster, TestResult, eventually, hub_config, node_config,
    workspace_binary, write_fake_codex_script,
};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ContentBlock};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Value, json};

/// Long enough for git on a busy machine.
const PATIENCE: Duration = Duration::from_secs(60);

fn qarig() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_qarig"))
}

struct Fixture {
    cluster: TestCluster,
    base: PathBuf,
    /// The dispatching machine's checkout.
    dev: PathBuf,
    /// The checkout of the test machine's owner.
    app: PathBuf,
    config: PathBuf,
}

impl Fixture {
    async fn start() -> TestResult<Self> {
        let fake_codex = workspace_binary(&qarig(), "fake-codex")?;
        let cluster = TestCluster::start_hub_only(&fake_codex, hub_config()?).await?;
        cluster.write_client_config()?;
        let base = std::fs::canonicalize(cluster.workspace().join(".."))?;
        let base = qarig_platform::paths::plain(&base);
        let config = base.join("gitconfig");
        std::fs::write(
            &config,
            "[user]\n\tname = Test\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n\
             [core]\n\tautocrlf = false\n",
        )?;
        let fixture = Self {
            dev: base.join("dev"),
            app: base.join("app"),
            cluster,
            base,
            config,
        };
        let base = &fixture.base;
        fixture.git(base, &["init", "--quiet", "--bare", "o.git"])?;
        fixture.git(base, &["clone", "--quiet", "o.git", "dev"])?;
        let dev = &fixture.dev;
        std::fs::write(dev.join(".gitignore"), "out/\n")?;
        std::fs::write(dev.join("a.txt"), "a\n")?;
        std::fs::write(dev.join("gone.txt"), "x\n")?;
        fixture.git(dev, &["add", "."])?;
        fixture.git(dev, &["commit", "--quiet", "-m", "pushed"])?;
        fixture.git(dev, &["push", "--quiet", "origin", "HEAD:main"])?;
        fixture.git(dev, &["fetch", "--quiet"])?;
        let remote = base.join("o.git").to_string_lossy().replace('\\', "/");
        fixture.git(base, &["clone", "--quiet", &remote, "app"])?;

        let mut node = node_config(&fixture.cluster.workspace());
        node.node.worktree_root = Some(base.join("wt"));
        let path = fixture.app.clone();
        node.repos.insert(RepoName::new("app"), RepoDef { path });
        let file = fixture.cluster.node_data_dir().join("node.toml");
        std::fs::write(file, toml::to_string(&node)?)?;
        Ok(fixture)
    }

    fn env(&self) -> [(&'static str, &Path); 3] {
        [
            ("TEST_NODE_CLEANUP_MS", Path::new("300")),
            ("GIT_CONFIG_GLOBAL", self.config.as_path()),
            ("GIT_CONFIG_NOSYSTEM", Path::new("1")),
        ]
    }

    async fn node(&self) -> TestResult<NodeProcess> {
        let program = workspace_binary(&qarig(), "test-node")?;
        let node = self.cluster.spawn_node_with(&program, &self.env())?;
        self.cluster.node_online().await?;
        Ok(node)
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

    /// Runs the CLI in the dispatching machine's checkout; its JSON, or its error.
    fn cli(&self, args: &[&str]) -> TestResult<Result<Value, String>> {
        let output = Command::new(qarig())
            .arg("--json")
            .args(args)
            .current_dir(&self.dev)
            .envs(self.env())
            .env("QARIG_HOME", self.cluster.data_dir())
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("QARIG_JOB_ID")
            .output()?;
        if output.status.success() {
            return Ok(Ok(serde_json::from_slice(&output.stdout)?));
        }
        Ok(Err(String::from_utf8_lossy(&output.stderr).into_owned()))
    }

    async fn finished(&self, dispatched: &Value) -> TestResult<Value> {
        let job = dispatched["job"].as_u64().ok_or("no job")?;
        self.cluster
            .api()?
            .job_until_within(job, PATIENCE, |view| view["state"] == "finished")
            .await
    }

    /// Everything in the dispatching machine's checkout, with its `.git`.
    fn everything(&self) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
        let mut found = BTreeMap::new();
        let mut pending = vec![self.dev.clone()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let content = std::fs::read(&path)?;
                    found.insert(path, content);
                }
            }
        }
        Ok(found)
    }

    /// The last prompt an agent got.
    fn prompt(&self) -> String {
        let log = self.cluster.fake_codex_log();
        log.iter()
            .rfind(|e| e["recv"]["method"] == "turn/start")
            .and_then(|e| e["recv"]["params"]["input"][0]["text"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn local_refs(&self) -> TestResult<usize> {
        let refs = self.git(&self.app, &["for-each-ref", "refs/qarig"])?;
        Ok(refs.lines().count())
    }
}

/// The path as an argument.
fn arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What is not pushed and not committed is tested as it is, with a program and a directory
/// beside it; after a fix the same agent gets the new code and a new version of the file. The
/// checkouts of both owners stay as they are, and once the worktree is old it goes with
/// everything that was made for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn code_that_is_not_pushed_is_tested_and_tested_again() -> TestResult {
    let f = Fixture::start().await?;
    let mut node = f.node().await?;
    let base = {
        std::fs::write(f.dev.join("b.txt"), "not pushed\n")?;
        f.git(&f.dev, &["add", "b.txt"])?;
        f.git(&f.dev, &["commit", "--quiet", "-m", "not pushed"])?;
        f.git(&f.dev, &["rev-parse", "HEAD"])?
    };
    std::fs::write(f.dev.join("a.txt"), "not committed\n")?;
    std::fs::write(f.dev.join("neu ä.txt"), "new\n")?;
    std::fs::remove_file(f.dev.join("gone.txt"))?;
    std::fs::create_dir(f.dev.join("out"))?;
    std::fs::write(f.dev.join("out").join("ignored"), "x")?;
    // Larger than one chunk.
    let setup = f.base.join("setup ü.bin");
    std::fs::write(&setup, vec![7u8; 9 * 1024 * 1024 + 5])?;
    let scripts = f.base.join("scripts");
    std::fs::create_dir_all(scripts.join("sub"))?;
    std::fs::write(scripts.join("sub").join("run.sh"), "echo 1\n")?;
    let before = f.everything()?;

    write_fake_codex_script(
        &f.cluster.codex_home(),
        json!([[
            { "tool": "report_checks", "args": { "results": [{ "id": "A1", "status": "failed", "baseline": "passed", "observation": "no" }] } },
            { "final": "A1 fails" }
        ]]),
    )?;
    let (setup_arg, scripts_arg) = (arg(&setup), arg(&scripts));
    let dispatch = [
        "dispatch",
        "--agent",
        TEST_AGENT,
        "--prompt",
        "Test it.",
        "--repo",
        "app",
        "--local",
        "--file",
        &setup_arg,
        "--file",
        &scripts_arg,
        "--check",
        "A1=It works",
        "--task",
        "mr-1",
    ];
    let first = f.finished(&f.cli(&dispatch)??).await?;
    assert_eq!(first["verdict"], "failed", "{first}");
    assert_eq!(f.everything()?, before);
    let dir = PathBuf::from(first["workingDirectory"].as_str().unwrap_or_default());
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
    assert_eq!(read("a.txt").as_deref(), Some("not committed\n"));
    assert_eq!(read("b.txt").as_deref(), Some("not pushed\n"));
    assert_eq!(read("neu ä.txt").as_deref(), Some("new\n"));
    assert_eq!(read("gone.txt"), None);
    assert!(!dir.join("out").exists());
    let files = dir.join(".qarig").join("files");
    assert_eq!(
        std::fs::read(files.join("setup ü.bin"))?,
        std::fs::read(&setup)?
    );
    assert_eq!(
        read(".qarig/files/scripts/sub/run.sh").as_deref(),
        Some("echo 1\n")
    );
    assert_eq!(f.git(&dir, &["status", "--porcelain"])?, "");
    assert_eq!(
        first["local"],
        json!({
            "base": base,
            "branch": "main",
            "unpushedCommits": 1,
            "changedFiles": ["a.txt", "gone.txt", "neu ä.txt"],
            "changedCount": 3,
        })
    );
    assert_eq!(first["files"][1]["name"], "scripts", "{first}");
    let prompt = f.prompt();
    for part in [
        &format!("git diff {base} HEAD"),
        "- `setup ü.bin`",
        "- `scripts` (a directory)",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    // The same content is the same version, on whatever machine.
    let again = f.finished(&f.cli(&dispatch)??).await?;
    assert_eq!(again["commit"], first["commit"]);
    let report = f.cluster.api()?.get("/api/v1/tasks/mr-1/report").await?;
    assert_eq!(
        report["jobs"][0]["commit"], report["latestCommit"],
        "{report}"
    );
    assert_eq!(report["jobs"][0]["local"]["changedCount"], 3, "{report}");

    // A fix, tested where the first round was.
    std::fs::write(f.dev.join("a.txt"), "fixed\n")?;
    std::fs::write(scripts.join("sub").join("run.sh"), "echo 2\n")?;
    write_fake_codex_script(
        &f.cluster.codex_home(),
        json!([[
            { "tool": "report_checks", "args": { "results": [{ "id": "A1", "status": "passed", "observation": "yes" }] } },
            { "final": "fixed" }
        ]]),
    )?;
    let earlier = first["id"].to_string();
    let go_on = [
        "continue",
        &earlier,
        "--prompt",
        "Fixed.",
        "--local",
        "--file",
        &scripts_arg,
    ];
    let second = f.finished(&f.cli(&go_on)??).await?;
    assert_eq!(second["verdict"], "passed", "{second}");
    assert_eq!(second["workingDirectory"], first["workingDirectory"]);
    assert_eq!(read("a.txt").as_deref(), Some("fixed\n"));
    assert_eq!(
        read(".qarig/files/scripts/sub/run.sh").as_deref(),
        Some("echo 2\n")
    );
    assert!(files.join("setup ü.bin").is_file());

    // Going on without new code: still that version, and said so.
    let earlier = second["id"].to_string();
    let go_on = ["continue", &earlier, "--prompt", "Once more."];
    let third = f.finished(&f.cli(&go_on)??).await?;
    assert_eq!(third["commit"], second["commit"], "{third}");
    assert_eq!(third["local"], second["local"], "{third}");

    // The owner's checkout has the refs that keep the code, and nothing else new.
    assert!(f.local_refs()? > 0);
    assert_eq!(
        f.git(&f.app, &["branch", "--format=%(refname)"])?,
        "refs/heads/main"
    );
    assert_eq!(f.git(&f.app, &["status", "--porcelain"])?, "");
    node.stop(Duration::from_secs(30))?;
    let db = rusqlite::Connection::open(f.cluster.node_data_dir().join("node.db"))?;
    db.execute(
        "UPDATE launches SET ended_at_ms = ended_at_ms - ?1",
        [8 * 24 * 3600 * 1000i64],
    )?;
    drop(db);
    let mut node = f.node().await?;
    let gone = eventually(PATIENCE, || async {
        (!dir.exists() && f.local_refs().ok()? == 0).then_some(())
    });
    if gone.await.is_err() {
        let kept = qarig_node::kept_worktrees(&f.cluster.node_data_dir())?;
        return Err(format!("the worktree stays: {kept:?}").into());
    }
    node.stop(Duration::from_secs(30))?;
    f.cluster.shutdown().await
}

/// An agent that worked in a directory cannot make the node write elsewhere the next time.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_an_agent_left_is_not_followed() -> TestResult {
    let f = Fixture::start().await?;
    let mut node = f.node().await?;
    let run = [
        "dispatch", "--agent", TEST_AGENT, "--prompt", "x", "--repo", "app",
    ];
    let first = f.finished(&f.cli(&run)??).await?;
    let dir = PathBuf::from(first["workingDirectory"].as_str().unwrap_or_default());
    let outside = f.base.join("outside");
    std::fs::create_dir(&outside)?;
    std::os::unix::fs::symlink(&outside, dir.join(".qarig"))?;
    let file = f.base.join("tool");
    std::fs::write(&file, "x")?;
    let (earlier, file) = (first["id"].to_string(), arg(&file));
    let go_on = ["continue", &earlier, "--prompt", "x", "--file", &file];
    let second = f.finished(&f.cli(&go_on)??).await?;
    assert_eq!(second["outcome"], "infra_error", "{second}");
    assert_eq!(std::fs::read_dir(&outside)?.count(), 0);
    node.stop(Duration::from_secs(30))?;
    f.cluster.shutdown().await
}

/// An orchestrator does the same through MCP, and learns which code is tested. Code the remote
/// has is tested as a commit of the remote.
#[tokio::test]
async fn an_orchestrator_sends_its_checkout_through_mcp() -> TestResult {
    let f = Fixture::start().await?;
    let mut node = f.node().await?;
    let command = tokio::process::Command::new(qarig()).configure(|cmd| {
        cmd.arg("mcp")
            .env("QARIG_HOME", f.cluster.data_dir())
            .envs(f.env())
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("QARIG_JOB_ID");
    });
    let client = ().serve(TokioChildProcess::new(command)?).await?;
    let call = |arguments: Value| {
        let mut all = json!({ "agent": TEST_AGENT, "prompt": "Test it.", "repo": "app" });
        for (key, value) in arguments.as_object().into_iter().flatten() {
            all[key] = value.clone();
        }
        let params = all.as_object().cloned().unwrap_or_default();
        let request = CallToolRequestParams::new(tools::DISPATCH_JOB).with_arguments(params);
        async {
            let result = client.call_tool(request).await?;
            let Some(ContentBlock::Text(text)) = result.content.first() else {
                return Err("no text".into());
            };
            let value: Value = serde_json::from_str(&text.text)?;
            TestResult::Ok((value, result.is_error == Some(true)))
        }
    };
    let head = f.git(&f.dev, &["rev-parse", "HEAD"])?;
    let (pushed, _) = call(json!({ "local": f.dev })).await?;
    assert_eq!(pushed["commit"], json!(head), "{pushed}");
    let view = f.finished(&pushed).await?;
    assert_eq!(
        (&view["commit"], &view["local"]),
        (&json!(head), &json!(null))
    );

    std::fs::write(f.dev.join("a.txt"), "changed\n")?;
    let (sent, _) = call(json!({ "local": f.dev, "files": [f.config] })).await?;
    assert_eq!(sent["local"]["changedFiles"], json!(["a.txt"]), "{sent}");
    let view = f.finished(&sent).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(view["files"][0]["name"], "gitconfig");

    for (wrong, why) in [
        (json!({ "local": "dev" }), "absolute"),
        (json!({ "local": f.dev, "ref": "main" }), "either"),
        (json!({ "files": [f.base.join("missing")] }), "missing"),
        (
            json!({ "files": [f.config], "no_worktree": true }),
            "no_worktree",
        ),
    ] {
        let (error, failed) = call(wrong).await?;
        let message = error["message"].as_str().unwrap_or_default();
        assert!(failed && message.contains(why), "{error}");
    }
    let _ = client.cancel().await;
    node.stop(Duration::from_secs(30))?;
    f.cluster.shutdown().await
}
