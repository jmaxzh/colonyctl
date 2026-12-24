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
//!
//! `ssh` also reads the user's configuration, and would open every port that is forwarded there
//! for the destination. No option switches those off without ours, so the hub asks `ssh -G`
//! (which connects to nothing) first and refuses such a destination ([`other_forwards`]).
//!
//! The processes are recorded in [`TUNNELS_FILE_NAME`]: where nothing ends them with a hub that
//! was killed (Unix), the next start does ([`end_left_behind`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use colonyctl_platform::{AttemptMarker, ProcessIdentity, ProcessTree, RecordedLaunch};
use colonyctl_protocol::api::{TunnelState, TunnelView};
use colonyctl_protocol::node::DEFAULT_NODE_PORT;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::core::{Change, Core};
use crate::layout::TUNNELS_FILE_NAME;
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

/// How long `ssh -G` may take. It only reads files, unless the user's configuration runs a
/// command (`Match exec`).
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Never ask anyone: neither `ssh` nor one it starts itself for a jump host, which gets the
/// environment but not our options.
const ENVIRONMENT: (&str, &str) = ("SSH_ASKPASS_REQUIRE", "never");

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
    let records = Arc::new(Records {
        file: core.data_dir.join(TUNNELS_FILE_NAME),
        running: Mutex::default(),
    });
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
                destination,
                records: Arc::clone(&records),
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
    args.extend(options());
    args.extend([
        "-R".to_owned(),
        format!("127.0.0.1:{DEFAULT_NODE_PORT}:127.0.0.1:{node_port}"),
        "--".to_owned(),
        destination.to_owned(),
    ]);
    args
}

fn options() -> impl Iterator<Item = String> {
    [
        "BatchMode=yes",
        "ExitOnForwardFailure=yes",
        "ConnectTimeout=10",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
        "ControlMaster=no",
        "ControlPath=none",
        "LogLevel=DEBUG1",
    ]
    .into_iter()
    .flat_map(|option| ["-o".to_owned(), option.to_owned()])
}

/// The ports the user's own `ssh` configuration forwards for `destination`, as `ssh -G` prints
/// them (`localforward 8080 [localhost]:80`). It connects to nothing. An error says why `ssh`
/// could not tell.
pub async fn other_forwards(ssh: &Path, destination: &str) -> Result<Vec<String>, String> {
    let mut command = Command::new(ssh);
    command
        .arg("-G")
        .args(options())
        .args(["--", destination])
        .env(ENVIRONMENT.0, ENVIRONMENT.1)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = ProcessTree::spawn(command).map_err(|e| e.to_string())?;
    let (stdout, stderr) = (tree.take_stdout(), tree.take_stderr());
    let forwards = async {
        let mut forwards = Vec::new();
        if let Some(stdout) = stdout {
            let mut lines = Lines::new(stdout);
            while let Some(line) = lines.next().await {
                forwards.extend(forward_line(&line));
            }
        }
        forwards
    };
    let error = async {
        let mut last = None;
        if let Some(stderr) = stderr {
            let mut lines = Lines::new(stderr);
            while let Some(line) = lines.next().await {
                last = error_line(&line).or(last);
            }
        }
        last
    };
    let ended = tokio::time::timeout(QUERY_TIMEOUT, async {
        let (forwards, error) = tokio::join!(forwards, error);
        (forwards, error, tree.wait().await)
    })
    .await;
    match ended {
        Ok((forwards, _, Ok(status))) if status.success() => Ok(forwards),
        Ok((_, error, status)) => Err(error.unwrap_or_else(|| match status {
            Ok(status) => format!("ssh -G ended ({status})"),
            Err(e) => format!("ssh -G ended ({e})"),
        })),
        Err(_) => Err(format!(
            "ssh -G did not end within {} s",
            QUERY_TIMEOUT.as_secs()
        )),
    }
}

/// A line of `ssh -G` that sets a forwarded port.
fn forward_line(line: &str) -> Option<String> {
    let line = line.trim();
    let (key, _) = line.split_once(' ')?;
    ["localforward", "remoteforward", "dynamicforward"]
        .contains(&key.to_ascii_lowercase().as_str())
        .then(|| line.chars().take(MAX_ERROR_CHARS).collect())
}

/// Why no tunnel is opened to a destination for which the user's configuration forwards
/// `forwards`.
fn refusal(destination: &str, forwards: &[String]) -> String {
    format!(
        "your ssh configuration also forwards ports for `{destination}` ({}), which a tunnel would \
         open; give the hub a host of its own without them",
        forwards.join(", ")
    )
}

/// The `ssh` processes that run, by node, on disk.
struct Records {
    file: PathBuf,
    running: Mutex<BTreeMap<String, RecordedSsh>>,
}

/// One of them. As for attempts, pid and start time are only comparable within one boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedSsh {
    pid: u32,
    start_time: u64,
    boot_id: String,
    marker: String,
}

impl Records {
    /// Records the process of `node`, or that none runs.
    fn set(&self, node: &str, ssh: Option<RecordedSsh>) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        match ssh {
            Some(ssh) => running.insert(node.to_owned(), ssh),
            None => running.remove(node),
        };
        let written = serde_json::to_vec(&*running)
            .map_err(std::io::Error::from)
            .and_then(|text| {
                colonyctl_platform::write_private_file(&self.file, &text)
                    .map_err(std::io::Error::other)
            });
        if let Err(e) = written {
            tracing::warn!(node, error = %e, "cannot record the tunnel's process");
        }
    }
}

/// Takes a process out of the record when its tunnel ends, however it ends.
struct Recorded<'a> {
    records: &'a Records,
    node: &'a str,
}

impl Drop for Recorded<'_> {
    fn drop(&mut self) {
        self.records.set(self.node, None);
    }
}

/// Ends the `ssh` processes that a hub which was killed left behind; they would hold the nodes'
/// ports. (On Windows they ended with it.) A process that merely has the pid of one is left
/// alone. For a data directory whose hub does not run.
pub async fn end_left_behind(data_dir: &Path) {
    let file = data_dir.join(TUNNELS_FILE_NAME);
    let recorded: BTreeMap<String, RecordedSsh> = std::fs::read(&file)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    if recorded.is_empty() {
        return;
    }
    let Ok(boot) = colonyctl_platform::boot_id() else {
        return;
    };
    let mut ended = true;
    for (node, ssh) in recorded {
        let launch = RecordedLaunch {
            root: Some(ProcessIdentity {
                pid: ssh.pid,
                start_time: ssh.start_time,
            }),
            boot_id: ssh.boot_id,
            marker: AttemptMarker::from_value(ssh.marker),
        };
        let killed = colonyctl_platform::kill_recorded_tree(&launch, &boot, KILL_TIMEOUT).await;
        if let Err(e) = killed {
            tracing::warn!(node, error = %e, "cannot end the ssh of an earlier run");
            ended = false;
        }
    }
    if ended {
        let _ = std::fs::remove_file(&file);
    }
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
    destination: String,
    marker: AttemptMarker,
    records: Arc<Records>,
}

impl Supervisor {
    async fn run(self) {
        let mut shutdown = self.core.shutdown_rx();
        let mut changes = self.core.subscribe();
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
        match other_forwards(&self.program, &self.destination).await {
            Ok(forwards) if forwards.is_empty() => {}
            Ok(forwards) => return refusal(&self.destination, &forwards),
            Err(e) => return e,
        }
        // Dropped after the process.
        let _recorded = Recorded {
            records: &self.records,
            node: &self.node,
        };
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .env(ENVIRONMENT.0, ENVIRONMENT.1)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        self.marker.apply(&mut command);
        let mut tree = match ProcessTree::spawn(command) {
            Ok(tree) => tree.with_marker(self.marker.clone()),
            Err(e) => return e.to_string(),
        };
        self.records.set(
            &self.node,
            Some(RecordedSsh {
                pid: tree.pid(),
                start_time: tree.identity().start_time,
                boot_id: colonyctl_platform::boot_id().unwrap_or_default(),
                marker: self.marker.value().to_owned(),
            }),
        );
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

    /// What OpenSSH 9.5 and 10.6 print for a host with every kind of forward.
    #[test]
    fn forwards_are_found_in_what_ssh_says() {
        let text = "host x\nclearallforwardings no\nexitonforwardfailure yes\nforwardx11 no\n\
                    gatewayports yes\ndynamicforward 1080\nlocalforward 8080 [localhost]:80\n\
                    localforward /tmp/a.sock [localhost]:81\nremoteforward 9001 [socks]:0\n\
                    forwardagent no\n";
        let forwards: Vec<String> = text.lines().filter_map(forward_line).collect();
        assert_eq!(
            forwards,
            [
                "dynamicforward 1080",
                "localforward 8080 [localhost]:80",
                "localforward /tmp/a.sock [localhost]:81",
                "remoteforward 9001 [socks]:0",
            ]
        );
        let text = refusal("me@x", &forwards[..1]);
        assert!(text.contains("dynamicforward 1080"), "{text}");
    }

    /// The machine's own `ssh`, if it has one, with a configuration of the test's: `-G` prints
    /// what it would do and connects to nothing.
    #[test]
    fn the_real_ssh_says_what_it_would_forward() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let config = dir.path().join("config");
        std::fs::write(
            &config,
            "Host with\n  LocalForward 8080 localhost:80\n  RemoteForward 9000 localhost:90\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let forwards = |host: &str| {
            let output = std::process::Command::new("ssh")
                .args(["-G", "-F"])
                .arg(&config)
                .args(options())
                .args(["--", host])
                .output()
                .ok()?;
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            Some(text.lines().filter_map(forward_line).count())
        };
        // Without ssh there is nothing to check.
        assert!(matches!(forwards("with.invalid"), None | Some(0)));
        assert!(matches!(forwards("with"), None | Some(2)));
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
