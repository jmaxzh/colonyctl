//! The hub and the node program as `up --install` and `node install` start them, with the real
//! binary in a temporary data directory: status file, log files, the request to stop, and on
//! Windows `colonyctl-background`. Nothing is registered at the operating system.

use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use colonyctl_platform::ProcessIdentity;
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_testkit::TestResult;
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(60);

/// A data directory with a node token, and the program started on it, ended with the test.
struct Setup {
    root: tempfile::TempDir,
    token: NodeToken,
    child: Option<Child>,
}

impl Setup {
    fn new() -> TestResult<Self> {
        let setup = Self {
            root: tempfile::Builder::new().prefix("cb").tempdir()?,
            token: NodeToken::generate(),
            child: None,
        };
        let port = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr();
        std::fs::create_dir_all(setup.home().join("node"))?;
        // Ports nothing else uses; no hub answers the node.
        std::fs::write(
            setup.home().join("colonyctl.toml"),
            format!(
                "[hub]\napi_port = {}\nnode_port = {}\n",
                port()?.port(),
                port()?.port()
            ),
        )?;
        std::fs::write(
            setup.home().join("node").join("node.toml"),
            format!(
                "[node]\nhub_url = \"ws://127.0.0.1:{}/v1/node\"\n",
                port()?.port()
            ),
        )?;
        std::fs::write(
            setup.home().join("node").join("node-token"),
            setup.token.expose(),
        )?;
        Ok(setup)
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn start(&mut self, program: PathBuf, args: &[&str]) -> TestResult {
        let child = Command::new(program)
            .args(args)
            .env("COLONYCTL_HOME", self.home())
            .env("CODEX_HOME", self.root.path().join("codex"))
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        self.child = Some(child);
        Ok(())
    }

    fn status(&self, program: &str) -> Option<Value> {
        let text = std::fs::read_to_string(self.file(program, "status")).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Waits until `program` is in `state` in a process other than `not`.
    fn until(
        &self,
        program: &str,
        state: &str,
        not: Option<ProcessIdentity>,
    ) -> TestResult<(ProcessIdentity, Value)> {
        until(|| {
            let status = self.status(program)?;
            let process = process(&status)?;
            (status["state"] == state && Some(process) != not).then_some((process, status))
        })
        .map_err(|e| format!("{program} {state}: {e}; log: {}", self.log(program)).into())
    }

    fn ask_to_stop(&self, program: &str, process: ProcessIdentity) -> TestResult {
        let request = json!({"pid": process.pid, "startTime": process.start_time});
        std::fs::write(self.file(program, "stop"), request.to_string())?;
        Ok(())
    }

    /// Asks `program` to stop if no job runs; the jobs it says do.
    fn ask_if_idle(&self, program: &str, process: ProcessIdentity, id: &str) -> TestResult<u64> {
        let request = json!({"pid": process.pid, "startTime": process.start_time,
            "onlyIfIdle": true, "id": id});
        std::fs::write(self.file(program, "stop"), request.to_string())?;
        until(|| {
            let text = std::fs::read_to_string(self.file(program, "stop-answer")).ok()?;
            let answer: Value = serde_json::from_str(&text).ok()?;
            (answer["id"] == id).then(|| answer["jobs"].as_u64())?
        })
        .map_err(|e| format!("no answer: {e}").into())
    }

    fn file(&self, program: &str, kind: &str) -> PathBuf {
        let dir = match program {
            "hub" => self.home(),
            _ => self.home().join("node"),
        };
        dir.join(format!("{program}-{kind}.json"))
    }

    /// Runs a CLI command with `--json` against this data directory's hub.
    fn cli(&self, args: &[&str]) -> TestResult<Value> {
        let output = Command::new(colonyctl())
            .arg("--json")
            .args(args)
            .env("COLONYCTL_HOME", self.home())
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("COLONYCTL_JOB_ID")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(format!("{args:?}: {output:?}").into());
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    /// Waits for the started process to end; its exit code.
    fn exit_code(&mut self) -> TestResult<Option<i32>> {
        let child = self.child.as_mut().ok_or("nothing was started")?;
        let status = until(|| child.try_wait().ok().flatten())
            .map_err(|e| format!("it did not end: {e}"))?;
        Ok(status.code())
    }

    /// Everything the log `name` holds.
    fn log(&self, name: &str) -> String {
        std::fs::read_dir(self.home().join("logs"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(name))
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
            .collect()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn process(status: &Value) -> Option<ProcessIdentity> {
    Some(ProcessIdentity {
        pid: u32::try_from(status["pid"].as_u64()?).ok()?,
        start_time: status["startTime"].as_u64()?,
    })
}

fn until<T>(mut check: impl FnMut() -> Option<T>) -> TestResult<T> {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = check() {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err("condition not met in time".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn colonyctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_colonyctl"))
}

#[test]
fn a_node_in_the_background() -> TestResult {
    let mut setup = Setup::new()?;
    // An upgrade waits for this program to be ready.
    let undecided = setup.home().join("upgrade.json");
    let upgrade = json!({"id": "1", "programs": [], "databases": [], "backedUp": true});
    std::fs::write(&undecided, upgrade.to_string())?;
    let backup = setup.home().join("upgrade-1");
    std::fs::create_dir(&backup)?;

    let args = ["node", "run", "--background"];
    setup.start(colonyctl(), &args)?;
    let (process, status) = setup.until("node", "ready", None)?;
    assert!(process.is_running());
    assert_eq!(status["background"], true, "{status}");
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert!(!stream(&setup)?.1, "only `up` runs the hub's own node");
    assert_eq!(status["sessionId"].is_u64(), cfg!(windows), "{status}");
    assert!(!undecided.exists(), "the upgrade is decided");
    assert!(backup.exists(), "its backup stays until the next start");

    // A request for an earlier process changes nothing; one for this process ends it.
    let earlier = ProcessIdentity {
        start_time: process.start_time - 1,
        ..process
    };
    setup.ask_to_stop("node", earlier)?;
    std::thread::sleep(Duration::from_millis(800));
    assert!(process.is_running());
    setup.ask_to_stop("node", process)?;
    assert_eq!(setup.exit_code()?, Some(0));
    assert_eq!(setup.status("node"), None);
    let log = setup.log("node");
    assert!(log.contains("the node connects to"), "{log}");
    assert!(!log.contains(&setup.token.expose()), "the token is logged");

    setup.start(colonyctl(), &args)?;
    setup.until("node", "ready", None)?;
    until(|| (!backup.exists()).then_some(()))?;
    Ok(())
}

/// Why it does not start is in the status file and in the log: nobody sees its stderr.
#[test]
fn a_program_that_cannot_start_says_why() -> TestResult {
    let mut setup = Setup::new()?;
    std::fs::remove_file(setup.home().join("node").join("node-token"))?;
    setup.start(colonyctl(), &["node", "run", "--background"])?;
    assert_eq!(setup.exit_code()?, Some(1));
    let (_, status) = setup.until("node", "failed", None)?;
    let error = status["lastError"]["message"].as_str().unwrap_or_default();
    assert!(error.contains("node token"), "{status}");
    assert!(setup.log("node").contains("node token"));
    Ok(())
}

/// The node's event stream and whether its records say that it is the hub's own node.
fn stream(setup: &Setup) -> TestResult<(String, bool)> {
    let conn = rusqlite::Connection::open_with_flags(
        setup.home().join("node").join("node.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    Ok(
        conn.query_row("SELECT stream_id, hubs_own FROM node_identity", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?,
    )
}

/// The hub with its local node. The login link of the board is not written to the log.
#[test]
fn a_hub_in_the_background() -> TestResult {
    let mut setup = Setup::new()?;
    setup.start(colonyctl(), &["up", "--background"])?;
    let (process, _) = setup.until("hub", "ready", None)?;
    let (same, _) = setup.until("node", "ready", None)?;
    assert_eq!(process, same);
    setup.ask_to_stop("hub", process)?;
    assert_eq!(setup.exit_code()?, Some(0));
    assert_eq!((setup.status("hub"), setup.status("node")), (None, None));
    let log = setup.log("hub");
    assert!(log.contains("the hub runs on"), "{log}");
    assert!(!log.contains("login?code="), "{log}");

    // The hub's own node gets a new token at every start, and stays the same node.
    let before = stream(&setup)?;
    assert!(before.1, "not started as the hub's own node");
    setup.start(colonyctl(), &["up", "--background"])?;
    setup.until("hub", "ready", None)?;
    assert_eq!(stream(&setup)?, before);
    Ok(())
}

/// A stop that must interrupt no job, as `down` and an upgrade ask for: declined while the
/// local node runs one, which goes on, and obeyed afterwards.
#[test]
fn a_hub_with_a_running_job_does_not_stop() -> TestResult {
    let mut setup = Setup::new()?;
    let fake_codex = colonyctl_testkit::workspace_binary(&colonyctl(), "fake-codex")?;
    let (codex, work) = (
        setup.root.path().join("codex"),
        setup.root.path().join("work"),
    );
    std::fs::create_dir_all(&work)?;
    colonyctl_testkit::write_fake_codex_scenario(&codex, "until-interrupted")?;
    let append = |file: PathBuf, text: String| {
        let before = std::fs::read_to_string(&file)?;
        std::fs::write(file, before + &text)
    };
    append(
        setup.home().join("colonyctl.toml"),
        "\n[agents.tester]\nruntime = \"codex\"\npermissions = \"full-access\"\n".to_owned(),
    )?;
    // JSON strings are TOML strings.
    append(
        setup.home().join("node").join("node.toml"),
        format!(
            "\n[policy]\nallowed_runtimes = [\"codex\"]\nmax_permissions = \"full-access\"\n\
             workspace_roots = [{}]\n\n[runtimes.codex]\nexecutable = {}\n",
            serde_json::to_string(&work)?,
            serde_json::to_string(&fake_codex)?
        ),
    )?;
    setup.start(colonyctl(), &["up", "--background"])?;
    let (process, _) = setup.until("hub", "ready", None)?;
    let work = work.to_string_lossy().into_owned();
    let dispatch = [
        "dispatch",
        "--agent",
        "tester",
        "--prompt",
        "x",
        "--workspace",
        &work,
    ];
    // The node connects a moment after the hub is ready.
    let job = until(|| setup.cli(&dispatch).ok())?["job"].to_string();
    let state = |state: &str| {
        until(|| (setup.cli(&["status", &job]).ok()?["state"] == state).then_some(()))
            .map_err(|e| format!("job {state}: {e}; log: {}", setup.log("hub")))
    };
    state("running")?;
    assert_eq!(setup.ask_if_idle("hub", process, "first")?, 1);
    std::thread::sleep(Duration::from_millis(700));
    assert!(process.is_running());
    state("running")?;
    setup.cli(&["stop", &job])?;
    state("finished")?;
    assert_eq!(setup.ask_if_idle("hub", process, "second")?, 0);
    assert_eq!(setup.exit_code()?, Some(0));
    Ok(())
}

/// The scheduled task's program with the real colonyctl: a killed node program is started
/// again, one that was asked to stop is not.
#[cfg(windows)]
#[test]
fn the_launcher_runs_the_node() -> TestResult {
    let mut setup = Setup::new()?;
    let bin = setup.home().join("bin");
    std::fs::create_dir(&bin)?;
    let launcher = colonyctl_testkit::workspace_binary(&colonyctl(), "colonyctl-background")?;
    std::fs::copy(colonyctl(), bin.join("colonyctl.exe"))?;
    std::fs::copy(launcher, bin.join("colonyctl-background.exe"))?;
    let home = setup.home().to_string_lossy().into_owned();
    setup.start(bin.join("colonyctl-background.exe"), &[&home, "node"])?;
    let (first, _) = setup.until("node", "ready", None)?;

    let killed = Command::new("taskkill")
        .args(["/F", "/PID", &first.pid.to_string()])
        .output()?;
    assert!(killed.status.success(), "{killed:?}");
    let (second, status) = setup.until("node", "ready", Some(first))?;
    let error = status["lastError"]["message"].as_str().unwrap_or_default();
    assert!(error.contains("ended without being stopped"), "{status}");

    setup.ask_to_stop("node", second)?;
    assert_eq!(setup.exit_code()?, Some(0), "the launcher ends too");
    assert!(!second.is_running());
    assert!(setup.log("launcher").contains("asked to stop"));
    Ok(())
}
