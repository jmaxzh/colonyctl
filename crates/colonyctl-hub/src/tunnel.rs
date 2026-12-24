//! SSH reverse tunnels (ADR 0025): for every registered node with `[nodes.<name>] ssh` the
//! hub runs the system's `ssh`, which makes the hub's node port reachable on the node's
//! loopback address, and starts it again when it ends.
//!
//! One supervisor task per configured node. It waits while the node is not registered (or
//! was forgotten), so `node add` and `node forget` take effect at once. The state it records
//! in [`Core::tunnels`] is what `ssh` said; [`view`] adds that a connected node proves a way
//! to the hub, whatever `ssh` printed.
//!
//! `ssh` runs with `LogLevel=DEBUG1`, because only then it says that the port is forwarded.
//! Its output names hosts, users and keys, so nothing of it is kept or logged but the last
//! line that is an error.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use colonyctl_platform::{AttemptMarker, ProcessTree, RecordedLaunch};
use colonyctl_protocol::api::{TunnelState, TunnelView};
use colonyctl_protocol::node::DEFAULT_NODE_PORT;
use rusqlite::OptionalExtension;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::core::{Change, Core};
use crate::util::{now_ms, ts};

/// The first wait before `ssh` is started again; it doubles up to [`MAX_WAIT`].
const FIRST_WAIT: Duration = Duration::from_secs(2);

/// The longest wait before `ssh` is started again.
const MAX_WAIT: Duration = Duration::from_secs(60);

/// An `ssh` that ran this long was a working tunnel: it would have given up on a connection
/// (`ConnectTimeout`) or on the port (`ExitOnForwardFailure`) long before. The next wait is
/// [`FIRST_WAIT`] again.
const STABLE_AFTER: Duration = Duration::from_secs(60);

/// How often a running `ssh` is checked for having ended, besides its output ending.
const EXIT_POLL: Duration = Duration::from_secs(1);

/// How long the processes of an ended tunnel may take to go.
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest line of `ssh`'s output that is looked at; the rest of the line is dropped.
const MAX_LINE: usize = 4096;

/// The longest error kept for people.
const MAX_ERROR_CHARS: usize = 300;

/// What `ssh` prints (at `DEBUG1`) when the node's sshd has opened the port.
const FORWARDED: &str = "remote forward success";

/// What a supervisor last knew of its tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tunnel {
    state: TunnelState,
    since_ms: i64,
    last_error: Option<String>,
}

/// The tunnel as the API shows it: a node that is connected (`online_since_ms`) has a way to
/// the hub, also when `ssh` did not say so or another program holds the tunnel.
pub(crate) fn view(core: &Core, node: &str, online_since_ms: Option<i64>) -> Option<TunnelView> {
    let tunnels = core.tunnels.lock().ok()?;
    Some(shown(tunnels.get(node)?, online_since_ms))
}

fn shown(tunnel: &Tunnel, online_since_ms: Option<i64>) -> TunnelView {
    let (state, since_ms) = match online_since_ms {
        Some(online) if tunnel.state != TunnelState::Up => (TunnelState::Up, online),
        _ => (tunnel.state, tunnel.since_ms),
    };
    TunnelView {
        state,
        last_error: tunnel.last_error.clone(),
        since: ts(since_ms),
    }
}

/// Starts the supervisors. `ssh` is the program to run; `node_port` the port the hub listens
/// on for nodes. They end when the hub shuts down, and their `ssh` with them.
pub(crate) fn start(core: &Arc<Core>, ssh: &Path, node_port: u16) -> Vec<JoinHandle<()>> {
    core.config
        .nodes
        .iter()
        .filter_map(|(name, entry)| Some((name.to_string(), entry.ssh.clone()?)))
        .enumerate()
        .map(|(index, (node, destination))| {
            let supervisor = Supervisor {
                core: Arc::clone(core),
                // The same after every start of the hub on this data directory.
                marker: AttemptMarker::new(
                    &format!("tunnel-{}", core.data_dir.display()),
                    index as u64,
                ),
                node,
                program: ssh.to_path_buf(),
                args: arguments(&destination, node_port),
            };
            tokio::spawn(supervisor.run())
        })
        .collect()
}

/// The command line of `ssh`. No prompts (nobody could answer them), an error when the port
/// cannot be forwarded, and keep-alives, so that a connection that silently died ends. A
/// shared connection of the user's own configuration is not used: the tunnel has to end with
/// this process.
fn arguments(destination: &str, node_port: u16) -> Vec<String> {
    let mut args = vec!["-N".to_owned()];
    for option in [
        "BatchMode=yes",
        "ExitOnForwardFailure=yes",
        "ConnectTimeout=10",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
        "ControlMaster=no",
        "ControlPath=none",
        "LogLevel=DEBUG1",
    ] {
        args.extend(["-o".to_owned(), option.to_owned()]);
    }
    args.extend([
        "-R".to_owned(),
        format!("127.0.0.1:{DEFAULT_NODE_PORT}:127.0.0.1:{node_port}"),
        "--".to_owned(),
        destination.to_owned(),
    ]);
    args
}

/// The waits between two starts of `ssh`.
#[derive(Debug)]
struct Waits(Duration);

impl Waits {
    /// The wait after a run that lasted `ran`.
    fn next(&mut self, ran: Duration) -> Duration {
        if ran >= STABLE_AFTER {
            self.0 = FIRST_WAIT;
        }
        let wait = self.0;
        self.0 = (wait * 2).min(MAX_WAIT);
        wait
    }
}

struct Supervisor {
    core: Arc<Core>,
    node: String,
    program: PathBuf,
    args: Vec<String>,
    marker: AttemptMarker,
}

impl Supervisor {
    async fn run(self) {
        let mut shutdown = self.core.shutdown_rx();
        let mut changes = self.core.subscribe();
        self.end_orphan().await;
        let mut waits = Waits(FIRST_WAIT);
        loop {
            if !self.registered() {
                self.forget();
                tokio::select! {
                    () = self.changed(&mut changes) => continue,
                    () = down(&mut shutdown) => return,
                }
            }
            let started = Instant::now();
            // Dropping `ssh` ends the process.
            let error = tokio::select! {
                error = self.ssh() => error,
                () = self.unregistered(&mut changes) => continue,
                () = down(&mut shutdown) => return,
            };
            let wait = waits.next(started.elapsed());
            self.failed(error, wait);
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.unregistered(&mut changes) => {}
                () = down(&mut shutdown) => return,
            }
        }
    }

    /// Runs `ssh` until it ends; returns why it did.
    async fn ssh(&self) -> String {
        self.set(TunnelState::Connecting);
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        self.marker.apply(&mut command);
        let mut tree = match ProcessTree::spawn(command) {
            Ok(tree) => tree.with_marker(self.marker.clone()),
            Err(e) => return e.to_string(),
        };
        let mut last_error = None;
        if let Some(stderr) = tree.take_stderr() {
            let mut lines = Lines::new(stderr);
            loop {
                let line = tokio::select! {
                    line = lines.next() => line,
                    // A helper of ssh may hold its output open.
                    () = tokio::time::sleep(EXIT_POLL) => match tree.root_try_wait() {
                        Ok(None) => continue,
                        _ => None,
                    },
                };
                let Some(line) = line else { break };
                if line.contains(FORWARDED) {
                    tracing::info!(node = self.node, "the SSH tunnel is up");
                    self.set(TunnelState::Up);
                } else if let Some(error) = error_line(&line) {
                    last_error = Some(error);
                }
            }
        }
        let status = tree.kill_tree(KILL_TIMEOUT).await;
        last_error.unwrap_or_else(|| match status {
            Ok(status) => format!("ssh ended ({status})"),
            Err(e) => format!("ssh ended ({e})"),
        })
    }

    fn set(&self, state: TunnelState) {
        self.update(|tunnel| tunnel.state = state);
    }

    fn failed(&self, error: String, wait: Duration) {
        let known =
            self.core.tunnels.lock().is_ok_and(|t| {
                t.get(&self.node).and_then(|t| t.last_error.as_ref()) == Some(&error)
            });
        if known {
            tracing::debug!(node = self.node, ?wait, "the SSH tunnel is down again");
        } else {
            tracing::warn!(
                node = self.node,
                error,
                "the SSH tunnel is down; trying again"
            );
        }
        self.update(|tunnel| {
            tunnel.state = TunnelState::Down;
            tunnel.last_error = Some(error);
        });
    }

    fn update(&self, change: impl FnOnce(&mut Tunnel)) {
        if let Ok(mut tunnels) = self.core.tunnels.lock() {
            let tunnel = tunnels.entry(self.node.clone()).or_insert(Tunnel {
                state: TunnelState::Connecting,
                since_ms: now_ms(),
                last_error: None,
            });
            let before = tunnel.state;
            change(tunnel);
            if tunnel.state != before {
                tunnel.since_ms = now_ms();
            }
        }
        self.core.publish(Change::Node(self.node.clone()));
    }

    fn forget(&self) {
        if let Ok(mut tunnels) = self.core.tunnels.lock() {
            tunnels.remove(&self.node);
        }
    }

    /// Whether the node is registered and not forgotten.
    fn registered(&self) -> bool {
        self.core
            .read(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT enabled FROM nodes WHERE name = ?1",
                        [&self.node],
                        |r| r.get::<_, bool>(0),
                    )
                    .optional()?)
            })
            .is_ok_and(|enabled| enabled == Some(true))
    }

    /// Waits until something about the node changed.
    async fn changed(&self, changes: &mut broadcast::Receiver<(u64, Change)>) {
        loop {
            match changes.recv().await {
                Ok((_, Change::Node(node))) if node != self.node => {}
                Ok((_, Change::Node(_))) | Err(broadcast::error::RecvError::Lagged(_)) => return,
                Ok(_) => {}
                // The hub is gone; its shutdown ends the supervisor.
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
    }

    async fn unregistered(&self, changes: &mut broadcast::Receiver<(u64, Change)>) {
        loop {
            self.changed(changes).await;
            if !self.registered() {
                return;
            }
        }
    }

    /// Unix: ends the `ssh` a hub that was killed left behind; it would hold the node's port.
    /// (On Windows it ended with the hub.)
    async fn end_orphan(&self) {
        let Ok(boot) = colonyctl_platform::boot_id() else {
            return;
        };
        let recorded = RecordedLaunch {
            root: None,
            boot_id: boot.clone(),
            marker: self.marker.clone(),
        };
        if let Err(e) = colonyctl_platform::kill_recorded_tree(&recorded, &boot, KILL_TIMEOUT).await
        {
            tracing::warn!(node = self.node, error = %e, "cannot end the ssh of an earlier run");
        }
    }
}

async fn down(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|down| *down).await;
}

/// The line as an error for people, unless it is one of the reports `ssh` prints at this log
/// level.
fn error_line(line: &str) -> Option<String> {
    const REPORTS: [&str; 6] = [
        "debug",
        "OpenSSH_",
        "Authenticated to ",
        "Transferred: ",
        "Bytes per second: ",
        "Warning: Permanently added ",
    ];
    let text: String = line
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_ERROR_CHARS)
        .collect();
    let text = text.trim();
    let report = text.is_empty() || REPORTS.iter().any(|prefix| text.starts_with(prefix));
    (!report).then(|| text.to_owned())
}

/// The lines of a stream, each cut to [`MAX_LINE`] bytes. [`Lines::next`] loses nothing when
/// it is cancelled.
struct Lines<R> {
    reader: R,
    line: Vec<u8>,
    unread: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
            unread: Vec::new(),
        }
    }

    /// The next line; `None` at the end of the stream.
    async fn next(&mut self) -> Option<String> {
        loop {
            let end = self.unread.iter().position(|b| *b == b'\n');
            let taken = end.unwrap_or(self.unread.len());
            let room = MAX_LINE.saturating_sub(self.line.len());
            self.line.extend(&self.unread[..taken.min(room)]);
            self.unread.drain(..end.map_or(taken, |end| end + 1));
            if end.is_some() {
                return Some(self.take_line());
            }
            let mut chunk = [0u8; 1024];
            match self.reader.read(&mut chunk).await {
                Ok(n) if n > 0 => self.unread.extend(&chunk[..n]),
                _ if self.line.is_empty() => return None,
                _ => return Some(self.take_line()),
            }
        }
    }

    fn take_line(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_forwards_the_node_port_only() {
        let args = arguments("me@win-laptop", 7611).join(" ");
        assert_eq!(
            args,
            "-N -o BatchMode=yes -o ExitOnForwardFailure=yes -o ConnectTimeout=10 \
             -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ControlMaster=no \
             -o ControlPath=none -o LogLevel=DEBUG1 \
             -R 127.0.0.1:7601:127.0.0.1:7611 -- me@win-laptop"
        );
    }

    #[test]
    fn waits_double_and_start_again_after_a_stable_run() {
        let mut waits = Waits(FIRST_WAIT);
        let short = Duration::from_secs(1);
        let seconds: Vec<u64> = (0..7).map(|_| waits.next(short).as_secs()).collect();
        assert_eq!(seconds, [2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(waits.next(STABLE_AFTER), FIRST_WAIT);
        assert_eq!(waits.next(short), FIRST_WAIT * 2);
    }

    #[test]
    fn only_errors_are_kept_of_what_ssh_prints() {
        for report in [
            "",
            "debug1: Reading configuration data /home/me/.ssh/config",
            "OpenSSH_9.5p1, LibreSSL 3.8.2",
            "Authenticated to win-laptop ([192.0.2.7]:22) using \"publickey\".",
            "Transferred: sent 2468, received 2380 bytes, in 12.3 seconds",
            "Bytes per second: sent 200.4, received 193.3",
        ] {
            assert_eq!(error_line(report), None, "{report}");
        }
        assert_eq!(
            error_line("Host key verification failed.\r").as_deref(),
            Some("Host key verification failed.")
        );
        let long = error_line(&"x".repeat(2000)).unwrap_or_default();
        assert_eq!(long.len(), MAX_ERROR_CHARS);
    }

    #[tokio::test]
    async fn lines_are_bounded() {
        let text = format!("first\r\n{}\nlast", "y".repeat(3 * MAX_LINE));
        let mut lines = Lines::new(text.as_bytes());
        assert_eq!(lines.next().await.as_deref(), Some("first\r"));
        assert_eq!(lines.next().await.map(|l| l.len()), Some(MAX_LINE));
        assert_eq!(lines.next().await.as_deref(), Some("last"));
        assert_eq!(lines.next().await, None);
    }

    #[test]
    fn a_connected_node_counts_as_up() {
        let tunnel = Tunnel {
            state: TunnelState::Connecting,
            since_ms: 1_000,
            last_error: Some("timed out".to_owned()),
        };
        assert_eq!(shown(&tunnel, None).state, TunnelState::Connecting);
        let up = shown(&tunnel, Some(5_000));
        assert_eq!((up.state, up.since), (TunnelState::Up, ts(5_000)));
        assert_eq!(up.last_error.as_deref(), Some("timed out"));
    }
}
