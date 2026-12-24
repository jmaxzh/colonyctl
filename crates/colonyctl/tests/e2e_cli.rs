//! The README quickstart through the real binary: `colonyctl init`, `colonyctl up` as a
//! child process (with `fake-codex` as the Codex executable), then `dispatch`, `wait`,
//! `status --json` and `stop` through the CLI, and a graceful shutdown of `up`.

use std::io::BufReader;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use colonyctl_testkit::{TestResult, logged_process, workspace_binary};
use serde_json::{Value, json};

fn colonyctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_colonyctl"))
}

/// The test's directories: `home/` (COLONYCTL_HOME), `codex/` (CODEX_HOME), `work/`.
struct Dirs {
    root: tempfile::TempDir,
}

impl Dirs {
    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }
    fn codex(&self) -> PathBuf {
        self.root.path().join("codex")
    }
    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }
}

/// `colonyctl` with the test's environment, never the user's data or Codex.
fn command(dirs: &Dirs) -> Command {
    let mut cmd = Command::new(colonyctl());
    cmd.env("COLONYCTL_HOME", dirs.home())
        .env("CODEX_HOME", dirs.codex())
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("COLONYCTL_JOB_ID")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    cmd
}

/// Runs a CLI command and returns its output.
fn run(dirs: &Dirs, args: &[&str]) -> TestResult<Output> {
    Ok(command(dirs).args(args).output()?)
}

/// Runs a CLI command with `--json`, expects exit code 0 and returns stdout as JSON.
fn json_ok(dirs: &Dirs, args: &[&str]) -> TestResult<Value> {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let output = run(dirs, &all)?;
    if !output.status.success() {
        return Err(format!(
            "colonyctl {args:?}: {} {} {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// A free port on 127.0.0.1 (released again, so `up` can bind it).
fn free_port() -> TestResult<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

/// Polls `check` every 100 ms for at most `timeout`.
fn until<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> TestResult<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(format!("condition not met within {timeout:?}").into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `colonyctl up`, stopped hard if the test fails before it stops it.
struct Up(Child);

impl Drop for Up {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Starts `colonyctl up --json` in its own process group (so that it alone receives the
/// stop request) and returns it with the line it printed.
fn start_up(dirs: &Dirs) -> TestResult<(Up, Value)> {
    let mut cmd = command(dirs);
    cmd.args(["--json", "up"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut up = Up(cmd.spawn()?);
    let stdout = up.0.stdout.take().ok_or("no stdout")?;
    // One JSON value (pretty-printed over several lines); `up` prints nothing more.
    let started = serde_json::Deserializer::from_reader(BufReader::new(stdout))
        .into_iter::<Value>()
        .next()
        .ok_or("`up` printed nothing")?
        .map_err(|e| format!("`up` did not print JSON: {e}"))?;
    Ok((up, started))
}

/// Asks `up` to stop the way a person at its console does (Ctrl+Break on Windows, where
/// Ctrl+C cannot be sent to one process group; SIGINT elsewhere).
fn request_stop(up: &Up) -> TestResult {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
        // SAFETY: plain call with a process group id this test created.
        let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, up.0.id()) };
        if ok == 0 {
            return Err(format!(
                "GenerateConsoleCtrlEvent: {}",
                std::io::Error::last_os_error()
            )
            .into());
        }
    }
    #[cfg(unix)]
    {
        let status = Command::new("kill")
            .args(["-INT", &up.0.id().to_string()])
            .status()?;
        if !status.success() {
            return Err(format!("kill -INT: {status}").into());
        }
    }
    Ok(())
}

fn write_scenario(dirs: &Dirs, scenario: &str) -> TestResult {
    std::fs::write(
        dirs.codex().join("fake-codex.json"),
        json!({ "scenario": scenario }).to_string(),
    )?;
    Ok(())
}

/// Sets the ports in `colonyctl.toml` and the Codex executable in `node.toml`, the edits
/// the README asks for.
fn configure(dirs: &Dirs, fake_codex: &Path) -> TestResult {
    let hub_file = dirs.home().join("colonyctl.toml");
    let text = std::fs::read_to_string(&hub_file)?;
    let ports = format!(
        "[hub]\napi_port = {}\nnode_port = {}\n",
        free_port()?,
        free_port()?
    );
    std::fs::write(&hub_file, text.replacen("[hub]\n", &ports, 1))?;
    let node_file = dirs.home().join("node").join("node.toml");
    let mut text = std::fs::read_to_string(&node_file)?;
    // A JSON string is a valid TOML basic string.
    text.push_str(&format!(
        "\n[runtimes.codex]\nexecutable = {}\n",
        serde_json::to_string(fake_codex)?
    ));
    std::fs::write(&node_file, text)?;
    Ok(())
}

#[test]
fn quickstart_through_the_cli() -> TestResult {
    let fake_codex = workspace_binary(&colonyctl(), "fake-codex")?;
    let dirs = Dirs {
        root: tempfile::Builder::new().prefix("cq").tempdir()?,
    };
    let repo = dirs.work().join("repo");
    std::fs::create_dir_all(&repo)?;
    std::fs::create_dir_all(dirs.codex())?;
    write_scenario(&dirs, "success")?;

    // init writes both files; `up` needs nothing else but the ports and the executable.
    let work = dirs.work();
    let init = json_ok(
        &dirs,
        &["init", "--workspace-root", &work.to_string_lossy()],
    )?;
    assert_eq!(init["written"].as_array().map(Vec::len), Some(2), "{init}");
    configure(&dirs, &fake_codex)?;

    let (mut up, started) = start_up(&dirs)?;
    let login = started["boardLoginUrl"].as_str().unwrap_or_default();
    assert!(login.contains("/board/login?code="), "{started}");
    until(Duration::from_secs(30), || {
        let nodes = json_ok(&dirs, &["status", "--nodes"]).ok()?;
        nodes
            .as_array()?
            .iter()
            .any(|n| n["name"] == "local" && n["online"] == true && n["acceptsNewWork"] == true)
            .then_some(())
    })
    .map_err(|e| format!("the local node did not come online: {e}"))?;
    // A new board login link while `up` runs.
    let link = json_ok(&dirs, &["board"])?;
    let url = link["url"].as_str().unwrap_or_default();
    assert!(url.contains("/board/login?code="), "{link}");

    let agents = json_ok(&dirs, &["status", "--agents"])?;
    assert_eq!(agents[0]["name"], "coder", "{agents}");

    let repo_arg = repo.to_string_lossy().into_owned();
    if colonyctl_platform::interactive_session() == Some(false) {
        refused_in_session_0(&dirs, &repo_arg)?;
    } else {
        jobs_complete_and_stop(&dirs, &repo_arg)?;
    }

    nodes_are_managed(&dirs)?;

    // A graceful shutdown: exit code 0, the locks released, no agent left behind.
    request_stop(&up)?;
    let status = until(Duration::from_secs(30), || up.0.try_wait().ok().flatten())
        .map_err(|e| format!("`up` did not stop: {e}"))?;
    assert!(status.success(), "up exited with {status}");
    let unreachable = run(&dirs, &["--json", "status"])?;
    assert_eq!(unreachable.status.code(), Some(8), "the hub is gone");
    let log = std::fs::read_to_string(dirs.codex().join("fake-codex.log"))?;
    for entry in log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        if entry["pid"].is_u64() {
            let agent = logged_process(&entry).ok_or("fake-codex logged no start time")?;
            assert!(!agent.is_running(), "fake-codex {} still runs", agent.pid);
        }
    }
    // The data directory is free for the next `up`.
    let (again, _) = start_up(&dirs)?;
    drop(again);
    Ok(())
}

/// Registers, drains, resumes and forgets a node; a dispatch that names it needs it to be
/// registered.
fn nodes_are_managed(dirs: &Dirs) -> TestResult {
    let file = dirs.root.path().join("spare.token");
    let path = file.to_string_lossy().into_owned();
    let add = ["node", "add", "spare", "--token-file", &path];
    let added = json_ok(dirs, &add)?;
    assert_eq!(added["node"], "spare", "{added}");
    let token = std::fs::read_to_string(&file)?;
    assert!(token.starts_with("cnode1."));
    assert!(!added.to_string().contains(token.trim()), "{added}");
    std::fs::remove_file(&file)?;
    assert_eq!(
        run(dirs, &add)?.status.code(),
        Some(4),
        "the name is in use"
    );

    let drained = json_ok(dirs, &["node", "drain", "spare", "--wait"])?;
    assert_eq!(drained["node"]["draining"], true, "{drained}");
    let resumed = json_ok(dirs, &["node", "resume", "spare"])?;
    assert_eq!(resumed["node"]["draining"], false, "{resumed}");
    let work = dirs.work().to_string_lossy().into_owned();
    let dispatch = [
        "dispatch",
        "--agent",
        "coder",
        "--prompt",
        "x",
        "--node",
        "spare",
        "--workspace",
        &work,
    ];
    let job = json_ok(dirs, &dispatch)?["job"].to_string();
    let forgotten = json_ok(dirs, &["node", "forget", "spare"])?;
    assert_eq!(forgotten["changed"], true, "{forgotten}");
    let view = json_ok(dirs, &["status", &job])?;
    assert_eq!(view["outcome"], "infra_error", "{view}");
    assert_eq!(run(dirs, &dispatch)?.status.code(), Some(5));
    json_ok(dirs, &add)?;
    Ok(())
}

/// Dispatches `coder` to `repo_arg`, waits for it to complete and checks its status; then
/// stops a running one.
fn jobs_complete_and_stop(dirs: &Dirs, repo_arg: &str) -> TestResult {
    // dispatch, wait, status
    let dispatched = json_ok(
        dirs,
        &[
            "dispatch",
            "--agent",
            "coder",
            "--prompt",
            "Say hello.",
            "--workspace",
            repo_arg,
        ],
    )?;
    assert_eq!(
        dispatched["task"].as_str().map(|t| t.starts_with("cli:")),
        Some(true)
    );
    let job = dispatched["job"].as_u64().ok_or("no job id")?.to_string();
    let waited = json_ok(dirs, &["wait", &job, "--timeout", "60s"])?;
    assert_eq!(waited["finished"][0]["outcome"], "completed", "{waited}");
    let status = json_ok(dirs, &["status", &job])?;
    assert_eq!(status["outcome"], "completed", "{status}");
    assert!(status["untrusted"]["finalMessage"].is_string(), "{status}");
    let list = json_ok(dirs, &["status"])?;
    assert_eq!(
        list["jobs"][0]["id"].as_u64().map(|id| id.to_string()),
        Some(job)
    );

    // stop a running job
    write_scenario(dirs, "until-interrupted")?;
    let dispatched = json_ok(
        dirs,
        &[
            "dispatch",
            "--agent",
            "coder",
            "--prompt",
            "Run on.",
            "--workspace",
            repo_arg,
        ],
    )?;
    let job = dispatched["job"].as_u64().ok_or("no job id")?.to_string();
    until(Duration::from_secs(30), || {
        let view = json_ok(dirs, &["status", &job]).ok()?;
        (view["state"] == "running").then_some(())
    })?;
    let stopped = json_ok(dirs, &["stop", &job, "--reason", "enough"])?;
    assert_eq!(stopped["changed"], true, "{stopped}");
    let waited = json_ok(dirs, &["wait", &job, "--timeout", "60s"])?;
    assert_eq!(waited["finished"][0]["outcome"], "stopped", "{waited}");
    Ok(())
}

/// In Windows session 0 (for example over SSH) Codex's sandboxed commands time out, so the
/// node refuses the quickstart's `coder` (`workspace-write`); with no other node the job
/// ends as `infra_error` without running.
fn refused_in_session_0(dirs: &Dirs, repo_arg: &str) -> TestResult {
    let dispatched = json_ok(
        dirs,
        &[
            "dispatch",
            "--agent",
            "coder",
            "--prompt",
            "Say hello.",
            "--workspace",
            repo_arg,
        ],
    )?;
    let job = dispatched["job"].as_u64().ok_or("no job id")?.to_string();
    let waited = json_ok(dirs, &["wait", &job, "--timeout", "60s"])?;
    let finished = &waited["finished"][0];
    assert_eq!(finished["outcome"], "infra_error", "{waited}");
    assert_eq!(
        finished["lastRejection"]["reason"], "runtime_unavailable",
        "{waited}"
    );
    Ok(())
}
