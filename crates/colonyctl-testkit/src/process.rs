//! The node and the hub programs in processes of their own (`test-node`, `test-hub`), and
//! process checks.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use colonyctl_platform::ProcessIdentity;
use serde_json::Value;

use crate::TestResult;

/// The identity of the running process with this pid: for a process the test knows runs
/// (one it started, a hub it just restarted). Later checks use
/// [`ProcessIdentity::is_running`], which a process that reuses the pid does not pass;
/// operating systems reuse pids, Windows within seconds.
pub fn running_process(pid: u32) -> Option<ProcessIdentity> {
    colonyctl_platform::process_identity(pid).ok().flatten()
}

/// The process a fake-codex log entry records (`pid` and `startTime`).
pub fn logged_process(entry: &Value) -> Option<ProcessIdentity> {
    Some(ProcessIdentity {
        pid: u32::try_from(entry["pid"].as_u64()?).ok()?,
        start_time: entry["startTime"].as_u64()?,
    })
}

/// The grandchild fake-codex left behind, from `grandchild.pid` in `codex_home` (`<pid>
/// <start time>`), once the grandchild has written it.
pub fn grandchild_process(codex_home: &Path) -> Option<ProcessIdentity> {
    let text = std::fs::read_to_string(codex_home.join("grandchild.pid")).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    let start_time = parts.next()?.parse().ok()?;
    (start_time != 0).then_some(ProcessIdentity { pid, start_time })
}

/// A `test-node` process: the node program with the Codex runtime running `fake-codex`.
/// Killed hard when dropped.
#[derive(Debug)]
pub struct NodeProcess {
    program: Program,
}

impl NodeProcess {
    /// Starts `test-node` with `env` added to its environment and waits until it reports
    /// that the node started.
    pub fn spawn(
        test_node: &Path,
        node_dir: &Path,
        hub_url: &str,
        fake_codex: &Path,
        codex_home: &Path,
        workspace_root: &Path,
        env: &[(&str, &Path)],
    ) -> TestResult<Self> {
        let mut command = Command::new(test_node);
        command
            .arg(node_dir)
            .arg(hub_url)
            .arg(fake_codex)
            .arg(codex_home)
            .arg(workspace_root)
            .envs(env.iter().copied());
        let (program, line) = Program::spawn("test-node", &mut command)?;
        if line != "ready" {
            return Err(format!("test-node did not start: `{line}`").into());
        }
        Ok(Self { program })
    }

    /// The process id.
    pub fn pid(&self) -> u32 {
        self.program.pid()
    }

    /// Ends the process at once (`TerminateProcess`, `SIGKILL`), like a crash or a power
    /// cut of the node program, and waits until it is gone.
    pub fn kill(&mut self) -> TestResult {
        self.program.kill()
    }

    /// Asks the node program to shut down cleanly (by closing its stdin) and waits up to
    /// `timeout` for it to exit.
    pub fn stop(&mut self, timeout: Duration) -> TestResult {
        self.program.stop(timeout)
    }
}

/// A `test-hub` process: the hub program on a test cluster's data directory, listening on
/// free ports of `127.0.0.1`. Killed hard when dropped.
#[derive(Debug)]
pub struct HubProcess {
    program: Program,
    api_addr: SocketAddr,
    node_addr: SocketAddr,
}

impl HubProcess {
    /// Starts `test-hub` on `data_dir` with the hub configuration in `config_file` and
    /// waits until the hub serves requests. With `node_token_file` the hub provisions the
    /// node `local` and writes its token there, like `colonyctl up`; without it the nodes
    /// keep their tokens (a restart).
    pub fn spawn(
        test_hub: &Path,
        data_dir: &Path,
        config_file: &Path,
        node_token_file: Option<&Path>,
    ) -> TestResult<Self> {
        let mut command = Command::new(test_hub);
        command.arg(data_dir).arg(config_file).arg("0").arg("0");
        if let Some(path) = node_token_file {
            command.arg(path);
        }
        let (program, line) = Program::spawn("test-hub", &mut command)?;
        let addrs = match line.split(' ').collect::<Vec<_>>().as_slice() {
            ["ready", api, node] => api.parse().ok().zip(node.parse().ok()),
            _ => None,
        };
        let Some((api_addr, node_addr)) = addrs else {
            return Err(format!("test-hub did not start: `{line}`").into());
        };
        Ok(Self {
            program,
            api_addr,
            node_addr,
        })
    }

    /// The process id.
    pub fn pid(&self) -> u32 {
        self.program.pid()
    }

    /// The address the API listens on.
    pub fn api_addr(&self) -> SocketAddr {
        self.api_addr
    }

    /// The address the node protocol listens on.
    pub fn node_addr(&self) -> SocketAddr {
        self.node_addr
    }

    /// Ends the process at once (`TerminateProcess`, `SIGKILL`), like a crash or a power
    /// cut of the hub program, wherever it is (a database transaction may be cut off
    /// halfway), and waits until it is gone.
    pub fn kill(&mut self) -> TestResult {
        self.program.kill()
    }

    /// Asks the hub program to shut down cleanly (by closing its stdin) and waits up to
    /// `timeout` for it to exit.
    pub fn stop(&mut self, timeout: Duration) -> TestResult {
        self.program.stop(timeout)
    }
}

/// A test program in a process of its own that reports on its first line of stdout that
/// it started, and shuts down cleanly when its stdin closes. Killed hard when dropped.
#[derive(Debug)]
struct Program {
    name: &'static str,
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Program {
    /// Starts `command` and returns the first line it prints, trimmed. Nothing may be
    /// printed after it: stdout is closed.
    fn spawn(name: &'static str, command: &mut Command) -> TestResult<(Self, String)> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take();
        let mut program = Self { name, child, stdin };
        let Some(stdout) = program.child.stdout.take() else {
            return Err(format!("{name} has no stdout").into());
        };
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line)?;
        let line = line.trim().to_owned();
        Ok((program, line))
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn kill(&mut self) -> TestResult {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    fn stop(&mut self, timeout: Duration) -> TestResult {
        self.stdin.take();
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("{} exited with {status}", self.name).into())
                };
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("{} did not stop in time", self.name).into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
