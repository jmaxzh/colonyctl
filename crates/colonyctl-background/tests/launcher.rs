//! The launcher with a harmless program (`fake-program`) in place of colonyctl, in a
//! temporary data directory. No scheduled task is created: the test starts the launcher.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use colonyctl_platform::ProcessIdentity;
use colonyctl_testkit::{TestResult, logged_process, workspace_binary};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

/// A data directory whose `bin/` holds the launcher and fake-program as `colonyctl.exe`.
struct Setup {
    dir: tempfile::TempDir,
    launcher: Option<Child>,
}

impl Setup {
    fn new(scenario: Value) -> TestResult<Self> {
        // A space in the path, as in many user names.
        let dir = tempfile::Builder::new().prefix("c b").tempdir()?;
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let launcher = Path::new(env!("CARGO_BIN_EXE_colonyctl-background"));
        std::fs::copy(launcher, bin.join("colonyctl-background.exe"))?;
        let program = workspace_binary(launcher, "fake-program")?;
        std::fs::copy(program, bin.join("colonyctl.exe"))?;
        let setup = Self {
            dir,
            launcher: None,
        };
        setup.scenario(scenario)?;
        Ok(setup)
    }

    fn scenario(&self, scenario: Value) -> TestResult {
        std::fs::write(self.home().join("fake-program.json"), scenario.to_string())?;
        Ok(())
    }

    fn home(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(self.home().join("bin").join("colonyctl-background.exe"));
        command.arg(self.home()).arg("node");
        command
    }

    fn start(&mut self) -> TestResult {
        self.launcher = Some(self.command().spawn()?);
        Ok(())
    }

    /// The log entries of the program itself, or of the processes it started.
    fn entries(&self, child: bool) -> Vec<Value> {
        std::fs::read_to_string(self.home().join("fake-program.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["child"] == child)
            .collect()
    }

    /// Waits until the program and its children have run `n` times; the last of each.
    fn runs(&self, n: usize) -> TestResult<[ProcessIdentity; 2]> {
        let last = |entries: Vec<Value>| {
            (entries.len() >= n)
                .then(|| entries.last().and_then(logged_process))
                .flatten()
        };
        until(|| Some([last(self.entries(false))?, last(self.entries(true))?]))
            .map_err(|e| format!("run {n}: {e}").into())
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        if let Some(launcher) = &mut self.launcher {
            let _ = launcher.kill();
            let _ = launcher.wait();
        }
    }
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

/// Killing the launcher ends the program and what the program started.
#[test]
fn everything_ends_with_the_launcher() -> TestResult {
    let mut setup = Setup::new(json!({}))?;
    setup.start()?;
    let processes = setup.runs(1)?;
    let entry = &setup.entries(false)[0];
    assert_eq!(entry["args"], json!(["node", "run", "--background"]));
    assert_eq!(entry["window"], false, "a console window");
    assert!(processes.iter().all(ProcessIdentity::is_running));

    // A second launcher on the same directory gives up.
    assert_eq!(setup.command().status()?.code(), Some(3));

    if let Some(launcher) = &mut setup.launcher {
        launcher.kill()?;
        launcher.wait()?;
    }
    until(|| (!processes.iter().any(ProcessIdentity::is_running)).then_some(()))?;
    Ok(())
}

/// A program that ends unexpectedly is started again, waiting longer each time; one that was
/// asked to stop (exit code 0) is not, and the launcher ends too.
#[test]
fn restarts_after_an_unexpected_end_only() -> TestResult {
    let mut setup = Setup::new(json!({ "exit": 7 }))?;
    setup.start()?;
    setup.runs(1)?;
    let first = Instant::now();
    setup.runs(2)?;
    let second = Instant::now();
    setup.scenario(json!({}))?;
    let [program, child] = setup.runs(3)?;
    let waits = [second - first, second.elapsed()];
    assert!(waits[0] >= Duration::from_millis(1500), "{waits:?}");
    assert!(waits[1] >= Duration::from_millis(3500), "{waits:?}");
    assert!(program.is_running());

    std::fs::write(setup.home().join("stop"), "")?;
    let status = until(|| setup.launcher.as_mut()?.try_wait().ok().flatten())?;
    assert_eq!(status.code(), Some(0));
    until(|| (!program.is_running() && !child.is_running()).then_some(()))?;
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(setup.entries(false).len(), 3);

    let logs = std::fs::read_dir(setup.home().join("logs"))?
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect::<String>();
    assert!(logs.contains("ended unexpectedly"), "{logs}");
    assert!(logs.contains("asked to stop"), "{logs}");
    Ok(())
}

#[test]
fn a_wrong_command_line_is_refused() -> TestResult {
    let launcher = env!("CARGO_BIN_EXE_colonyctl-background");
    assert_eq!(Command::new(launcher).status()?.code(), Some(2));
    let dir = tempfile::tempdir()?;
    let status = Command::new(launcher)
        .arg(dir.path())
        .arg("other")
        .status()?;
    assert_eq!(status.code(), Some(2));
    Ok(())
}
