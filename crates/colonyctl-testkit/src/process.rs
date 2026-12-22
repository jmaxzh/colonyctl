//! The node program in a process of its own (`test-node`), and process checks.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use crate::TestResult;

/// Whether a process with this pid is running.
pub fn process_alive(pid: u32) -> bool {
    matches!(colonyctl_platform::process_identity(pid), Ok(Some(_)))
}

/// A `test-node` process: the node program with the Codex runtime running `fake-codex`.
/// Killed hard when dropped.
#[derive(Debug)]
pub struct NodeProcess {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl NodeProcess {
    /// Starts `test-node` and waits until it reports that the node started.
    pub fn spawn(
        test_node: &Path,
        node_dir: &Path,
        hub_url: &str,
        fake_codex: &Path,
        codex_home: &Path,
        workspace_root: &Path,
    ) -> TestResult<Self> {
        let mut child = Command::new(test_node)
            .arg(node_dir)
            .arg(hub_url)
            .arg(fake_codex)
            .arg(codex_home)
            .arg(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take();
        let mut process = Self { child, stdin };
        let Some(stdout) = process.child.stdout.take() else {
            return Err("test-node has no stdout".into());
        };
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line)?;
        if line.trim() != "ready" {
            return Err(format!("test-node did not start: `{}`", line.trim()).into());
        }
        Ok(process)
    }

    /// The process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Ends the process at once (`TerminateProcess`, `SIGKILL`), like a crash or a power
    /// cut of the node program, and waits until it is gone.
    pub fn kill(&mut self) -> TestResult {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    /// Asks the node program to shut down cleanly (by closing its stdin) and waits up to
    /// `timeout` for it to exit.
    pub fn stop(&mut self, timeout: Duration) -> TestResult {
        self.stdin.take();
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("test-node exited with {status}").into())
                };
            }
            if std::time::Instant::now() >= deadline {
                return Err("test-node did not stop in time".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for NodeProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
