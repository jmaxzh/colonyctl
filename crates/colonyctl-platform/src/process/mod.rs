//! Process trees that die with their owner, and process identities that survive pid
//! reuse (architecture §7, ADR 0015, spike S3).
//!
//! - [`ProcessTree::spawn`] starts a command so that its whole tree can be ended at once:
//!   on Windows in a Job Object with kill-on-close (`process-wrap`), so the tree also
//!   dies when the owner (the node program) dies, even if it is killed hard; on Unix as
//!   the leader of a new process group, which the owner kills when the tree is dropped
//!   and, after a restart of the owner, with [`kill_recorded_tree`].
//! - [`ProcessIdentity`] is the pid plus the process start time, so a restarted node can
//!   tell whether a recorded process is still the same one.
//! - [`AttemptMarker`] is an environment variable the node sets in every agent process.
//!   On Unix it finds an attempt's processes when the node crashed after spawning but
//!   before it recorded the pid, and it confirms that the members of a process group are
//!   really the attempt's before the group is killed.
//!
//! On Unix, a descendant that leaves the process group (`setsid`) is not tracked; cgroups
//! on Linux are considered for M2.

use std::process::ExitStatus;
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};

use crate::PlatformError;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

/// How often liveness is polled while waiting for a tree to end.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Identifies a process across pid reuse: the pid plus the platform's process start
/// time. Only comparable within one boot of the machine.
///
/// `start_time` is compared for equality only. It is the Windows creation time as a
/// `FILETIME` (100 ns intervals since 1601), the Linux start time in clock ticks since
/// boot, and the macOS start time in microseconds since the Unix epoch. These are the
/// same units as the node protocol's `ProcessIdentity`. A start time of 0 means it could
/// not be read; such an identity never matches a running process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessIdentity {
    /// The process id.
    pub pid: u32,
    /// The platform's process start time.
    pub start_time: u64,
}

impl ProcessIdentity {
    /// Whether a process with this pid is running and has the same start time. Errors
    /// while querying (for example a process of another user) count as "not this
    /// process".
    pub fn is_running(&self) -> bool {
        self.start_time != 0
            && matches!(process_identity(self.pid), Ok(Some(found)) if found == *self)
    }
}

/// The identity of the running process with this pid, or `None` if there is none (an
/// exited process that was not reaped yet counts as not running).
pub fn process_identity(pid: u32) -> Result<Option<ProcessIdentity>, PlatformError> {
    Ok(imp::query(pid)?.and_then(|info| {
        info.alive.then_some(ProcessIdentity {
            pid,
            start_time: info.start_time,
        })
    }))
}

/// The environment variable that carries an [`AttemptMarker`] into every agent process.
pub const ATTEMPT_MARKER_ENV_VAR: &str = "COLONYCTL_ATTEMPT";

/// A value unique to one attempt on this machine, set as [`ATTEMPT_MARKER_ENV_VAR`] in
/// the agent's environment before it is spawned (descendants inherit it):
/// `<owner>-<attempt>`, where the node uses its instance id as owner and the attempt's
/// lease epoch as attempt.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttemptMarker(String);

impl AttemptMarker {
    /// The marker of `attempt` (the lease epoch) of the node instance `owner`.
    pub fn new(owner: &str, attempt: u64) -> Self {
        Self(format!("{owner}-{attempt}"))
    }

    /// The value of [`ATTEMPT_MARKER_ENV_VAR`].
    pub fn value(&self) -> &str {
        &self.0
    }

    /// Adds [`ATTEMPT_MARKER_ENV_VAR`] to `command`'s environment.
    pub fn apply(&self, command: &mut Command) {
        command.env(ATTEMPT_MARKER_ENV_VAR, &self.0);
    }

    /// The `NAME=value` entry as it appears in a process environment.
    #[cfg(unix)]
    fn entry(&self) -> String {
        format!("{ATTEMPT_MARKER_ENV_VAR}={}", self.0)
    }
}

/// What a node recorded about an attempt's process, to end it after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedLaunch {
    /// The root process, if the node recorded it before it stopped (`None` when it
    /// stopped between spawning and recording the pid).
    pub root: Option<ProcessIdentity>,
    /// The boot during which the attempt was launched.
    pub boot_id: String,
    /// The attempt's marker.
    pub marker: AttemptMarker,
}

/// What [`kill_recorded_tree`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordedTree {
    /// Nothing of the recorded tree was running (or the pid now belongs to another
    /// process, which was left alone).
    Gone,
    /// The tree was running and has been ended.
    Killed,
    /// Processes that may belong to the tree are running, but could not be confirmed as
    /// the attempt's (Unix: the root is gone and the members of its process group do not
    /// carry the attempt's marker, or the platform cannot read process environments).
    /// Nothing was killed; the node reports it and keeps the attempt's resources busy.
    Unverified,
}

/// Ends the process tree of an attempt recorded before a restart of the owner, and waits
/// up to `timeout` until it is gone. `current_boot` is the machine's boot id now: if the
/// attempt was launched in another boot, nothing of it can run any more.
///
/// - Windows: if the root still runs with the recorded start time, it and all its
///   descendants (found by parent pid, each created no earlier than its parent) are
///   terminated. Otherwise nothing is done: the Job Object's kill-on-close already ended
///   the tree when the owner died, also when it died before recording the root.
/// - Unix, root recorded: if the root still runs with the recorded start time, its
///   process group is killed. If the pid now belongs to another process, the group no
///   longer exists. If no process has the pid, the group's remaining members are only
///   killed when every one of them carries the attempt's marker (a group id can be
///   reused once the group is empty); otherwise the result is
///   [`RecordedTree::Unverified`].
/// - Unix, root not recorded: every process carrying the attempt's marker is killed.
pub async fn kill_recorded_tree(
    recorded: &RecordedLaunch,
    current_boot: &str,
    timeout: Duration,
) -> Result<RecordedTree, PlatformError> {
    if recorded.boot_id != current_boot {
        return Ok(RecordedTree::Gone);
    }
    let outcome = match recorded.root {
        Some(root) => imp::kill_recorded(root, &recorded.marker)?,
        None => imp::kill_marked(&recorded.marker)?,
    };
    if outcome == RecordedTree::Killed {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let alive = match recorded.root {
                Some(root) => imp::recorded_tree_alive(root)?,
                None => imp::marked_alive(&recorded.marker)?,
            };
            if !alive {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(PlatformError::TreeStillRunning {
                    pid: recorded.root.map_or(0, |root| root.pid),
                    waited_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                });
            }
            if recorded.root.is_none() {
                // Processes started while the first signals were sent get another one.
                imp::kill_marked(&recorded.marker)?;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
    Ok(outcome)
}

/// Whether processes of a recorded tree may still run: the root with its recorded start
/// time, or (Windows) descendants of it, (Unix) members of its process group; without a
/// recorded root, processes carrying the attempt's marker. Nothing of a tree launched in
/// another boot runs.
pub fn recorded_tree_alive(
    recorded: &RecordedLaunch,
    current_boot: &str,
) -> Result<bool, PlatformError> {
    if recorded.boot_id != current_boot {
        return Ok(false);
    }
    match recorded.root {
        Some(root) => imp::recorded_tree_alive(root),
        None => imp::marked_alive(&recorded.marker),
    }
}

/// A process started so that its whole tree can be ended at once, and that is ended when
/// this value is dropped.
///
/// On Windows the tree also ends when the owning process dies (Job Object with
/// kill-on-close). On Unix it is a new process group; if the owner dies without dropping
/// this value, the owner kills the group after its restart with [`kill_recorded_tree`].
#[derive(Debug)]
pub struct ProcessTree {
    child: Box<dyn ChildWrapper>,
    identity: ProcessIdentity,
    /// The root's exit status once it was observed (the root is reaped then).
    root_status: Option<ExitStatus>,
    tree_gone: bool,
}

impl ProcessTree {
    /// Starts `command` as the root of a new process tree. Configure stdio and the
    /// environment (including [`ATTEMPT_MARKER_ENV_VAR`], see [`AttemptMarker`]) on the
    /// command before calling this; the pipes are available through `take_stdin` and
    /// friends.
    pub fn spawn(command: Command) -> Result<Self, PlatformError> {
        let program = command
            .as_std()
            .get_program()
            .to_string_lossy()
            .into_owned();
        let mut wrap = CommandWrap::from(command);
        #[cfg(windows)]
        wrap.wrap(process_wrap::tokio::JobObject);
        #[cfg(unix)]
        wrap.wrap(process_wrap::tokio::ProcessGroup::leader());
        wrap.wrap(KillOnDrop);
        let child = wrap
            .spawn()
            .map_err(|source| PlatformError::Spawn { program, source })?;
        let pid = child.id().ok_or_else(|| {
            PlatformError::os(
                "spawn",
                std::io::Error::other("the started process has no pid"),
            )
        })?;
        // A process that already exited may no longer report its start time; 0 then.
        let start_time = imp::query(pid)
            .ok()
            .flatten()
            .map_or(0, |info| info.start_time);
        Ok(Self {
            child,
            identity: ProcessIdentity { pid, start_time },
            root_status: None,
            tree_gone: false,
        })
    }

    /// The root process's id.
    pub fn pid(&self) -> u32 {
        self.identity.pid
    }

    /// The root process's identity, to be recorded before talking to the process.
    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    /// Takes the root's stdin, if it was piped.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin().take()
    }

    /// Takes the root's stdout, if it was piped.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout().take()
    }

    /// Takes the root's stderr, if it was piped.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr().take()
    }

    /// Waits for the root to exit. On Windows this also waits until every process in the
    /// tree has exited. On Unix descendants may outlive the root; call
    /// [`ProcessTree::kill_tree`] afterwards to make sure the tree is gone.
    pub async fn wait(&mut self) -> Result<ExitStatus, PlatformError> {
        let status = self
            .child
            .wait()
            .await
            .map_err(|e| PlatformError::os("wait", e))?;
        self.root_status = Some(status);
        if cfg!(windows) || !imp::group_alive(self.identity.pid) {
            self.tree_gone = true;
        }
        Ok(status)
    }

    /// The root's exit status, if it has exited (on Windows: once the whole tree has;
    /// on Unix as soon as the root has, see [`ProcessTree::root_try_wait`]).
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, PlatformError> {
        #[cfg(windows)]
        {
            let status = self
                .child
                .try_wait()
                .map_err(|e| PlatformError::os("wait", e))?;
            if let Some(status) = status {
                self.root_status = Some(status);
                self.tree_gone = true;
            }
            Ok(status)
        }
        #[cfg(unix)]
        {
            self.root_try_wait()
        }
    }

    /// The root's exit status, if the root itself has exited, whether or not other
    /// processes of the tree still run (they may hold the root's output pipes open).
    ///
    /// The root is reaped through the process handle of the started command itself, so
    /// the runtime knows it is gone and never signals its pid again.
    pub fn root_try_wait(&mut self) -> Result<Option<ExitStatus>, PlatformError> {
        if let Some(status) = self.root_status {
            return Ok(Some(status));
        }
        // The wrappers (Job Object, process group) wrap the started command directly.
        let status = self
            .child
            .inner_mut()
            .try_wait()
            .map_err(|e| PlatformError::os("wait", e))?;
        self.root_status = status;
        Ok(status)
    }

    /// Whether processes of the tree other than the root may still run, after the root
    /// exited (Windows: the Job Object is not empty; Unix: the root's process group still
    /// has members).
    pub fn descendants_alive(&mut self) -> Result<bool, PlatformError> {
        if self.tree_gone {
            return Ok(false);
        }
        #[cfg(windows)]
        {
            Ok(self.try_wait()?.is_none())
        }
        #[cfg(unix)]
        {
            Ok(imp::group_alive(self.identity.pid))
        }
    }

    /// Sends the kill to every process in the tree without waiting (Windows: terminates
    /// the Job Object; Unix: `SIGKILL` to the process group).
    pub fn start_kill(&mut self) -> Result<(), PlatformError> {
        match self.child.start_kill() {
            Ok(()) => Ok(()),
            // The tree is already gone.
            Err(e) if imp::is_already_gone(&e) => Ok(()),
            Err(e) => Err(PlatformError::os("kill", e)),
        }
    }

    /// Kills every process in the tree and waits up to `timeout` until all of them are
    /// gone. Returns the root's exit status. Fails with
    /// [`PlatformError::TreeStillRunning`] when processes remain at the deadline (for
    /// example a process stuck in the kernel, or a group member the node may not
    /// signal); the node then reports the attempt's end with `treeGone: false`.
    pub async fn kill_tree(&mut self, timeout: Duration) -> Result<ExitStatus, PlatformError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let pid = self.identity.pid;
        let still_running = |waited: Duration| PlatformError::TreeStillRunning {
            pid,
            waited_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
        };
        self.start_kill()?;
        let status = match tokio::time::timeout_at(deadline, self.wait()).await {
            Ok(status) => status?,
            Err(_) => return Err(still_running(timeout)),
        };
        while imp::group_alive(pid) {
            if tokio::time::Instant::now() >= deadline {
                return Err(still_running(timeout));
            }
            // Members that were started while the first signal was sent get another one.
            imp::kill_group(pid);
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        self.tree_gone = true;
        Ok(status)
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        // Windows: dropping the child closes the Job Object, which kills the tree.
        // Unix: kill the group unless it is known to be gone.
        if !self.tree_gone {
            imp::kill_group(self.identity.pid);
        }
    }
}

/// What the platform reports about a pid.
#[derive(Debug, Clone, Copy)]
struct ProcessInfo {
    start_time: u64,
    alive: bool,
}
