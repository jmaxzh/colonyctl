//! The hub's shared state: the database connection, the live view of connected nodes,
//! change notifications for the board stream and waiters, and the scheduler's wake-up.
//!
//! Lock order: the database before `nodes`; code holding `nodes` never touches the
//! database. Database work runs in short synchronous sections; everything that must
//! happen after a commit (board events, frames to nodes, waking waiters and the
//! scheduler) is collected in [`Effects`] and applied once the transaction committed.
//! Frames are queued before the database is released, so nodes get commands in the order
//! their transactions committed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use qarig_protocol::Sha256Digest;
use qarig_protocol::api::{ApiError, ErrorDetail, WaitingFor};
use qarig_protocol::config::HubConfig;
use qarig_protocol::domain::RuntimeId;
use qarig_protocol::ids::{JobId, ResourceName};
use qarig_protocol::node::auth::{AccountHmacKey, BlobToken};
use qarig_protocol::node::{HubFrame, ProtocolVersion, Rejected, ResourceState, ResourceStatus};
use qarig_protocol::usage::RateLimitSnapshot;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::{Notify, broadcast, mpsc, watch};

use crate::keys::NodeKeys;
use crate::quota::{self, Quota};
use crate::tunnel::Tunnel;
use crate::util::now_ms;

/// How often nodes send heartbeats, in seconds (`welcome.heartbeatIntervalS`).
pub(crate) const HEARTBEAT_INTERVAL_S: u32 = 15;

/// The upload lock of one blob of one node.
pub(crate) type BlobLock = std::sync::Arc<tokio::sync::Mutex<()>>;

/// An internal failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Fail {
    /// SQLite failed.
    #[error("database error: {0}")]
    Sql(#[from] rusqlite::Error),
    /// A request-level error for the API.
    #[error("{}", .0.message)]
    Api(Box<ApiError>),
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

impl Fail {
    /// An API error.
    pub(crate) fn api(detail: ErrorDetail, message: impl Into<String>) -> Self {
        Self::Api(Box::new(ApiError::new(detail, message)))
    }

    /// `invalid_request` naming a field.
    pub(crate) fn invalid(field: Option<&str>, message: impl Into<String>) -> Self {
        Self::api(
            ErrorDetail::InvalidRequest {
                field: field.map(str::to_owned),
            },
            message,
        )
    }

    /// `not_found`.
    pub(crate) fn not_found(entity: &str, id: impl ToString) -> Self {
        let id = id.to_string();
        Self::api(
            ErrorDetail::NotFound {
                entity: entity.to_owned(),
                id: id.clone(),
            },
            format!("{entity} {id} not found"),
        )
    }
}

impl From<serde_json::Error> for Fail {
    fn from(e: serde_json::Error) -> Self {
        Self::Other(format!("JSON: {e}"))
    }
}

/// Something that changed, for the board stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// A job (and therefore its task and the counts).
    Job(u64),
    /// A node.
    Node(String),
    /// The nodes the hub waits to reconcile with changed (`BoardSnapshot.hubPaused`, and
    /// every node's `pausedReason`).
    HubPaused,
    /// Whether the hub has room for nodes' files changed (`BoardSnapshot.storageWarnings`).
    Storage,
    /// A new step of a job.
    Step {
        /// The job.
        job: u64,
        /// The attempt.
        attempt: u32,
        /// The step.
        seq: u64,
    },
}

/// What to do after a transaction committed.
#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// Jobs whose view changed.
    pub jobs: BTreeSet<u64>,
    /// Nodes whose view changed.
    pub nodes: BTreeSet<String>,
    /// New steps.
    pub steps: Vec<(u64, u32, u64)>,
    /// Frames to send to nodes.
    pub frames: Vec<(String, HubFrame)>,
    /// A job finished or needs attention: wake waiters.
    pub wake: bool,
    /// Something changed that may allow new assignments.
    pub kick: bool,
    /// The nodes the hub waits to reconcile with changed.
    pub hub_paused: bool,
}

impl Effects {
    /// Records a changed job.
    pub(crate) fn job(&mut self, id: u64) {
        self.jobs.insert(id);
    }

    /// Records a frame for a node.
    pub(crate) fn send(&mut self, node: &str, frame: HubFrame) {
        self.frames.push((node.to_owned(), frame));
    }
}

/// What the connection task sends to its node.
#[derive(Debug)]
pub(crate) enum Outgoing {
    /// A frame.
    Frame(Box<HubFrame>),
    /// A final `rejected` frame, then close.
    Close(Rejected),
}

/// An authenticated node connection.
#[derive(Debug)]
pub(crate) struct ConnInfo {
    /// Unique per connection.
    pub id: u64,
    /// The connection task's queue.
    pub tx: mpsc::UnboundedSender<Outgoing>,
    /// The blob endpoint's bearer token for this connection.
    pub blob_token: BlobToken,
    /// Whether the protocol majors match (otherwise: backlog only, no work).
    pub compatible: bool,
    /// The negotiated protocol version; `None` when the majors differ. Frames are
    /// narrowed to what it defines ([`Core::send_frame`]).
    pub protocol: Option<ProtocolVersion>,
    /// Whether the first reconciliation of this connection is done (new work waits for
    /// it).
    pub ready: bool,
    /// When the connection authenticated (hub clock).
    pub online_since_ms: i64,
    /// Lease epochs this connection was already sent `stop_job (lease_revoked)` for.
    pub revoked_sent: HashSet<u64>,
    /// Whether this connection's `authenticate` showed that the hub lost state or that
    /// the node's instance changed: one of the signs without which the hub adopts no
    /// attempt it does not know (protocol §7.2).
    pub lost_state_sign: bool,
    /// The `highestLeaseEpoch` of this connection's `authenticate` (0 when none): the hub
    /// adopts no attempt with a higher epoch (protocol §7.2).
    pub highest_lease_epoch: u64,
}

/// The longest time between two readings of an [`AwakeClock`] that counts. The scheduler reads
/// it every second.
const LONGEST_GAP: Duration = Duration::from_secs(10);

/// Counts the time since the hub started in which it ran: not the time its machine slept, and
/// not the jumps of the system clock. A node cannot come back while the hub sleeps, so that
/// time must not cost it its jobs.
#[derive(Debug)]
pub(crate) struct AwakeClock(Mutex<(Instant, Duration)>);

impl AwakeClock {
    /// A clock that starts at `at`.
    pub(crate) fn new(at: Instant) -> Self {
        Self(Mutex::new((at, Duration::ZERO)))
    }

    /// The time counted until `at`.
    pub(crate) fn reading(&self, at: Instant) -> Duration {
        let mut clock = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (last, counted) = *clock;
        let counted = counted + at.saturating_duration_since(last).min(LONGEST_GAP);
        *clock = (last.max(at), counted);
        counted
    }
}

/// What the hub knows about a node beyond the database.
#[derive(Debug, Default)]
pub(crate) struct NodeLive {
    /// The connection, when online.
    pub conn: Option<ConnInfo>,
    /// Since when the node is offline (hub clock), for people and for who waits.
    pub offline_since_ms: i64,
    /// The same on the hub's [`AwakeClock`]; counts towards `lost_after_s`.
    pub offline_since_awake: Duration,
    /// When the latest heartbeat or probe result arrived (hub clock).
    pub last_heartbeat_ms: i64,
    /// When the attempts the node reports were last reconciled with the hub's (hub
    /// clock; protocol §7.2). A job a node rejected with `stale_epoch` waits for this.
    pub reconciled_at_ms: i64,
    /// Resource states from the latest heartbeat and the probe results since
    /// ([`Self::take_heartbeat_resources`]).
    pub resources: Vec<ResourceStatus>,
    /// The resources whose state in `resources` a probe result reported after the latest
    /// heartbeat.
    probed: HashSet<ResourceName>,
    /// Quotas from the latest heartbeat and the events since; until the first heartbeat after
    /// the hub started, those it stored ([`crate::store::latest_rate_limits`]).
    pub rate_limits: Vec<RateLimitSnapshot>,
    /// Whether the node says it is draining itself (`node drain` is in the database).
    pub draining: bool,
    /// How far the node's clock is ahead of the hub's, from the latest heartbeat.
    pub clock_skew_ms: i64,
}

impl NodeLive {
    /// Whether the node is connected.
    pub(crate) fn online(&self) -> bool {
        self.conn.is_some()
    }

    /// The quota of the node's agent accounts at `now` (hub clock).
    pub(crate) fn quota(&self, now: i64) -> BTreeMap<RuntimeId, Quota> {
        quota::by_runtime(&self.rate_limits, now, self.clock_skew_ms)
    }

    /// Takes one window that an event reported; one that is older than what is known
    /// (events wait in the node's outbox, heartbeats do not) changes nothing. Returns whether
    /// it was taken.
    pub(crate) fn take_rate_limit(&mut self, snapshot: &RateLimitSnapshot) -> bool {
        let known = self
            .rate_limits
            .iter_mut()
            .find(|s| s.runtime == snapshot.runtime && s.limit_id == snapshot.limit_id);
        match known {
            Some(known) if known.observed_at > snapshot.observed_at => false,
            Some(known) => {
                known.clone_from(snapshot);
                true
            }
            None => {
                self.rate_limits.push(snapshot.clone());
                true
            }
        }
    }

    /// Takes the resource states of a heartbeat; returns whether they changed.
    ///
    /// A heartbeat runs no probe commands: it reports a resource that has a probe as
    /// `unknown` unless an attempt holds it or processes of an ended attempt still run.
    /// Such an `unknown` tells nothing new about a `free`, `busy` or `missing` that a
    /// probe result reported since the previous heartbeat, so that state stays until the
    /// next heartbeat. Every other state the heartbeat reports replaces it, and its
    /// `unknown` replaces `held` and a `busy` that names a job: the heartbeat would still
    /// report those if they were still true.
    pub(crate) fn take_heartbeat_resources(&mut self, reported: &[ResourceStatus]) -> bool {
        fn key(r: &ResourceStatus) -> (&ResourceName, ResourceState, Option<JobId>, bool) {
            (&r.name, r.state, r.held_by, r.locked)
        }
        let probed = std::mem::take(&mut self.probed);
        let merged: Vec<ResourceStatus> = reported
            .iter()
            .map(|status| {
                let kept = (status.state == ResourceState::Unknown
                    && probed.contains(&status.name))
                .then(|| self.resources.iter().find(|r| r.name == status.name))
                .flatten()
                .filter(|r| {
                    r.held_by.is_none()
                        && matches!(
                            r.state,
                            ResourceState::Free | ResourceState::Busy | ResourceState::Missing
                        )
                });
                kept.unwrap_or(status).clone()
            })
            .collect();
        let changed = !self.resources.iter().map(key).eq(merged.iter().map(key));
        self.resources = merged;
        changed
    }

    /// Takes the resource states of a probe result.
    pub(crate) fn take_probed_resources(&mut self, probed: Vec<ResourceStatus>) {
        for status in probed {
            self.probed.insert(status.name.clone());
            match self.resources.iter_mut().find(|r| r.name == status.name) {
                Some(existing) => *existing = status,
                None => self.resources.push(status),
            }
        }
    }
}

/// The hub's shared state.
pub(crate) struct Core {
    /// The data directory.
    pub data_dir: PathBuf,
    /// The configuration.
    pub config: HubConfig,
    /// The bound API address.
    pub api_addr: SocketAddr,
    /// When this hub process started (hub clock).
    pub started_ms: i64,
    /// How long it has been running since.
    pub awake: AwakeClock,
    /// The highest job id in use when this hub process started, before `--after-restore`
    /// skipped ahead: the restore cutoff if a node shows that the database was restored.
    pub job_at_start: u64,
    db: Mutex<Connection>,
    /// The API token (64 hex characters).
    pub api_token: String,
    /// The account HMAC key (sent in `welcome` from protocol 1.1 on).
    pub account_hmac_key: AccountHmacKey,
    /// The derived node keys.
    pub node_keys: NodeKeys,
    /// Live node state by name.
    pub nodes: Mutex<HashMap<String, NodeLive>>,
    /// The SSH tunnels the hub keeps, by node ([`crate::tunnel`]).
    pub tunnels: Mutex<HashMap<String, Tunnel>>,
    /// Why queued jobs wait, as of the latest scheduler pass.
    pub waiting: Mutex<HashMap<u64, WaitingFor>>,
    /// The latest successfully built snapshot hash of every agent.
    pub agent_hashes: Mutex<HashMap<String, Sha256Digest>>,
    changes: broadcast::Sender<(u64, Change)>,
    change_seq: AtomicU64,
    finished: watch::Sender<u64>,
    /// Wakes the scheduler.
    pub kick: Notify,
    /// One-time board login codes and their expiry (hub clock).
    pub logins: Mutex<HashMap<String, i64>>,
    /// Board session cookies and their expiry (hub clock).
    pub sessions: Mutex<HashMap<String, i64>>,
    shutdown: watch::Sender<bool>,
    /// Turns `true` when the hub is ended like a killed process (tests).
    crashed: watch::Sender<bool>,
    /// Handshakes started in the current second: `(second, count)`.
    pub handshakes: Mutex<(i64, u32)>,
    /// Connections that have not authenticated yet.
    pub unauthenticated: AtomicUsize,
    /// Serialises the uploads of one blob of one node (`(node, sha256)`): a stuck upload
    /// holds up only retries of the same blob, never other uploads.
    pub blob_locks: Mutex<HashMap<(String, String), BlobLock>>,
    /// The uploads refused for lack of room since the hub started (`blobs`).
    pub refused_uploads: Mutex<crate::blobs::RefusedUploads>,
    next_conn: AtomicU64,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("data_dir", &self.data_dir)
            .field("api_addr", &self.api_addr)
            .finish_non_exhaustive()
    }
}

/// What [`Core::new`] needs.
pub(crate) struct CoreParts {
    pub data_dir: PathBuf,
    pub config: HubConfig,
    pub api_addr: SocketAddr,
    pub db: Connection,
    pub api_token: String,
    pub account_hmac_key: AccountHmacKey,
    pub node_keys: NodeKeys,
    pub first_change_id: u64,
    pub job_at_start: u64,
    pub agent_hashes: HashMap<String, Sha256Digest>,
}

impl Core {
    /// Assembles the shared state.
    pub(crate) fn new(parts: CoreParts) -> Self {
        let (changes, _) = broadcast::channel(1024);
        let (finished, _) = watch::channel(0);
        let (shutdown, _) = watch::channel(false);
        let (crashed, _) = watch::channel(false);
        Self {
            data_dir: parts.data_dir,
            config: parts.config,
            api_addr: parts.api_addr,
            started_ms: now_ms(),
            awake: AwakeClock::new(Instant::now()),
            job_at_start: parts.job_at_start,
            db: Mutex::new(parts.db),
            api_token: parts.api_token,
            account_hmac_key: parts.account_hmac_key,
            node_keys: parts.node_keys,
            nodes: Mutex::new(HashMap::new()),
            tunnels: Mutex::new(HashMap::new()),
            waiting: Mutex::new(HashMap::new()),
            agent_hashes: Mutex::new(parts.agent_hashes),
            changes,
            change_seq: AtomicU64::new(parts.first_change_id),
            finished,
            kick: Notify::new(),
            logins: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            shutdown,
            crashed,
            handshakes: Mutex::new((0, 0)),
            unauthenticated: AtomicUsize::new(0),
            blob_locks: Mutex::new(HashMap::new()),
            refused_uploads: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
        }
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>, Fail> {
        self.db
            .lock()
            .map_err(|_| Fail::Other("the database lock is poisoned".to_owned()))
    }

    /// Runs `f` in an immediate transaction, commits, then applies the effects.
    ///
    /// The frames are queued while the database is still locked. A `stop_job` is
    /// committed after the `start_job` of its attempt, and nodes ignore a stop for an
    /// attempt they do not know: if it could overtake, the stop would be lost and the job
    /// would run on.
    pub(crate) fn write<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>, &mut Effects) -> Result<T, Fail>,
    ) -> Result<T, Fail> {
        let mut fx = Effects::default();
        let value = {
            let mut conn = self.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = f(&tx, &mut fx)?;
            tx.commit()?;
            for (node, frame) in std::mem::take(&mut fx.frames) {
                self.send_frame(&node, frame);
            }
            value
        };
        self.apply(fx);
        Ok(value)
    }

    /// Runs `f` with the connection, for reads.
    pub(crate) fn read<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, Fail>,
    ) -> Result<T, Fail> {
        let conn = self.conn()?;
        f(&conn)
    }

    /// Applies effects that need no order between transactions; [`Self::write`] has
    /// queued the frames already.
    pub(crate) fn apply(&self, fx: Effects) {
        for job in fx.jobs {
            self.publish(Change::Job(job));
        }
        for node in fx.nodes {
            self.publish(Change::Node(node));
        }
        for (job, attempt, seq) in fx.steps {
            self.publish(Change::Step { job, attempt, seq });
        }
        if fx.hub_paused {
            self.publish(Change::HubPaused);
        }
        debug_assert!(fx.frames.is_empty(), "frames are queued by `write`");
        if fx.wake {
            self.finished.send_modify(|n| *n += 1);
        }
        if fx.kick {
            self.kick.notify_one();
        }
    }

    /// Broadcasts a change to board streams.
    pub(crate) fn publish(&self, change: Change) {
        let id = self.change_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.changes.send((id, change));
    }

    /// The latest change id.
    pub(crate) fn change_id(&self) -> u64 {
        self.change_seq.load(Ordering::Relaxed)
    }

    /// Subscribes to changes.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<(u64, Change)> {
        self.changes.subscribe()
    }

    /// Subscribes to "a job finished" notifications.
    pub(crate) fn finished_rx(&self) -> watch::Receiver<u64> {
        self.finished.subscribe()
    }

    /// Queues a frame for a connected node; dropped when the node is offline (commands
    /// are never queued, protocol §7). The frame is first narrowed to what the
    /// connection's negotiated version defines ([`narrow_frame`]).
    pub(crate) fn send_frame(&self, node: &str, frame: HubFrame) {
        if let Ok(nodes) = self.nodes.lock()
            && let Some(conn) = nodes.get(node).and_then(|n| n.conn.as_ref())
            && let Some(frame) = narrow_frame(frame, conn.protocol)
        {
            let _ = conn.tx.send(Outgoing::Frame(Box::new(frame)));
        }
    }

    /// A new connection id.
    pub(crate) fn next_conn_id(&self) -> u64 {
        self.next_conn.fetch_add(1, Ordering::Relaxed)
    }

    /// Ends the hub like a killed process: node connections end at once, without
    /// `rejected` and without recording anything (tests, `HubHandle::crash`).
    pub(crate) fn crash(&self) {
        self.crashed.send_replace(true);
    }

    /// A receiver that turns `true` when the hub is crashed.
    pub(crate) fn crashed_rx(&self) -> watch::Receiver<bool> {
        self.crashed.subscribe()
    }

    /// Signals shutdown to every task.
    pub(crate) fn begin_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// A receiver that turns `true` on shutdown.
    pub(crate) fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Whether the hub is shutting down.
    pub(crate) fn shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// Locks the live node table.
    pub(crate) fn live(&self) -> MutexGuard<'_, HashMap<String, NodeLive>> {
        match self.nodes.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// A frame as a node of the negotiated version `protocol` may receive it (protocol §5.1):
/// `collect` keeps only the items that version defines and is dropped when none is left,
/// and also when the majors differ (`None`: such a node gets no commands). Other frames
/// are unchanged. A `start_job` can need no narrowing: the scheduler offers a job that
/// needs a registered repository, the user's plugins or skills only to a node that reports
/// them, which an older node never does.
pub(crate) fn narrow_frame(frame: HubFrame, protocol: Option<ProtocolVersion>) -> Option<HubFrame> {
    match frame {
        HubFrame::Collect(mut collect) => {
            let version = protocol?;
            collect.items.retain(|item| item.introduced_in() <= version);
            (!collect.items.is_empty()).then_some(HubFrame::Collect(collect))
        }
        other => Some(other),
    }
}

/// Waits until `rx` turns `true`.
pub(crate) async fn wait_shutdown(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|down| *down).await;
}

#[cfg(test)]
mod tests {
    use qarig_protocol::Timestamp;

    use super::*;

    fn status(state: ResourceState, held_by: Option<u64>) -> ResourceStatus {
        ResourceStatus {
            name: ResourceName::new("phone"),
            state,
            held_by: held_by.map(JobId::new),
            detail: None,
            locked: false,
            checked_at: Timestamp::now(),
        }
    }

    fn state(node: &NodeLive) -> Option<(ResourceState, Option<u64>)> {
        node.resources
            .first()
            .map(|r| (r.state, r.held_by.map(JobId::get)))
    }

    #[test]
    fn collect_is_narrowed_to_the_negotiated_version() {
        use qarig_protocol::ids::{AttemptNo, LeaseEpoch};
        use qarig_protocol::node::{Collect, CollectItem};
        let collect = |items: Vec<CollectItem>| {
            HubFrame::Collect(Collect {
                job: JobId::new(1),
                attempt: AttemptNo::FIRST,
                lease_epoch: LeaseEpoch::new(1),
                items,
            })
        };
        let items = |frame: Option<HubFrame>| match frame {
            Some(HubFrame::Collect(c)) => Some(c.items),
            _ => None,
        };
        let all = collect(CollectItem::ALL.to_vec());
        assert_eq!(
            items(narrow_frame(all.clone(), Some(ProtocolVersion::new(1, 3)))),
            Some(CollectItem::ALL.to_vec())
        );
        assert_eq!(
            items(narrow_frame(all.clone(), Some(ProtocolVersion::new(1, 2)))),
            Some(vec![
                CollectItem::RawOutput,
                CollectItem::Transcript,
                CollectItem::Otel
            ])
        );
        assert_eq!(
            items(narrow_frame(all.clone(), Some(ProtocolVersion::new(1, 0)))),
            Some(vec![CollectItem::RawOutput, CollectItem::Transcript])
        );
        assert_eq!(items(narrow_frame(all, None)), None);
        assert!(
            narrow_frame(
                collect(vec![CollectItem::Otel]),
                Some(ProtocolVersion::new(1, 0))
            )
            .is_none()
        );
    }

    /// Frames leave in the order their transactions committed: while a committed
    /// transaction has not queued its frames yet, no other transaction starts. Otherwise a
    /// `stop_job` could overtake the `start_job` of the same attempt, and the node, which
    /// ignores a stop for an attempt it does not know, would then run the job to its end.
    #[test]
    fn frames_are_queued_in_commit_order() -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{Arc, mpsc as std_mpsc};
        use std::time::Duration;

        use qarig_protocol::ids::{AttemptNo, LeaseEpoch};
        use qarig_protocol::node::{Collect, CollectItem};

        let dir = tempfile::tempdir()?;
        let core = Arc::new(Core::new(CoreParts {
            data_dir: dir.path().to_path_buf(),
            config: HubConfig::default(),
            api_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            db: crate::db::open_in_memory()?,
            api_token: String::new(),
            account_hmac_key: AccountHmacKey::random(),
            node_keys: NodeKeys::load(&dir.path().join("node-keys"))?,
            first_change_id: 0,
            job_at_start: 0,
            agent_hashes: HashMap::new(),
        }));
        let (tx, mut queue) = mpsc::unbounded_channel();
        core.live().entry("n".to_owned()).or_default().conn = Some(ConnInfo {
            id: 1,
            tx,
            blob_token: BlobToken::random(),
            compatible: true,
            protocol: Some(ProtocolVersion::new(1, 1)),
            ready: true,
            online_since_ms: 0,
            revoked_sent: HashSet::new(),
            lost_state_sign: false,
            highest_lease_epoch: 0,
        });
        let frame = |job: u64| {
            HubFrame::Collect(Collect {
                job: JobId::new(job),
                attempt: AttemptNo::FIRST,
                lease_epoch: LeaseEpoch::new(job),
                items: vec![CollectItem::RawOutput],
            })
        };
        // A transaction that says when it runs, then sends one frame.
        let write = |job: u64| {
            let core = Arc::clone(&core);
            let (entered, running) = std_mpsc::channel();
            let thread = std::thread::spawn(move || {
                core.write(|_, fx| {
                    let _ = entered.send(());
                    fx.send("n", frame(job));
                    Ok(())
                })
                .is_ok()
            });
            (running, thread)
        };

        // Holding the node table stops the first transaction where it queues its frame.
        let table = core.live();
        let (first_running, first) = write(1);
        first_running.recv_timeout(Duration::from_secs(10))?;
        let (second_running, second) = write(2);
        let overtaken = second_running
            .recv_timeout(Duration::from_millis(300))
            .is_ok();
        drop(table);
        assert!(first.join().unwrap_or(false));
        assert!(second.join().unwrap_or(false));
        assert!(
            !overtaken,
            "the second transaction ran before the first queued its frame"
        );
        let mut jobs = Vec::new();
        while let Ok(Outgoing::Frame(frame)) = queue.try_recv() {
            if let HubFrame::Collect(collect) = *frame {
                jobs.push(collect.job.get());
            }
        }
        assert_eq!(jobs, [1, 2]);
        Ok(())
    }

    #[test]
    fn a_heartbeat_unknown_keeps_what_a_probe_reported_since_the_previous_heartbeat() {
        let unknown = [status(ResourceState::Unknown, None)];
        for probed in [
            ResourceState::Busy,
            ResourceState::Free,
            ResourceState::Missing,
        ] {
            let mut node = NodeLive::default();
            assert!(node.take_heartbeat_resources(&unknown));
            node.take_probed_resources(vec![status(probed, None)]);
            // The next heartbeat runs no probe: its `unknown` is no news.
            assert!(!node.take_heartbeat_resources(&unknown), "{probed:?}");
            assert_eq!(state(&node), Some((probed, None)));
            // The one after it no longer counts the probe as recent.
            assert!(node.take_heartbeat_resources(&unknown), "{probed:?}");
            assert_eq!(state(&node), Some((ResourceState::Unknown, None)));
        }
    }

    #[test]
    fn a_heartbeat_replaces_what_it_reports_itself() {
        let mut node = NodeLive::default();
        // A state the heartbeat knows replaces a probed one.
        node.take_probed_resources(vec![status(ResourceState::Busy, None)]);
        assert!(node.take_heartbeat_resources(&[status(ResourceState::Held, Some(7))]));
        assert_eq!(state(&node), Some((ResourceState::Held, Some(7))));
        // `held` or a `busy` naming a job, probed or not, ends when the heartbeat says
        // `unknown`: the attempt released the resource, or its processes are gone.
        for (probed, held_by) in [
            (ResourceState::Held, Some(7)),
            (ResourceState::Busy, Some(7)),
        ] {
            node.take_probed_resources(vec![status(probed, held_by)]);
            assert!(node.take_heartbeat_resources(&[status(ResourceState::Unknown, None)]));
            assert_eq!(state(&node), Some((ResourceState::Unknown, None)));
        }
        // A resource the heartbeat no longer lists is gone.
        node.take_probed_resources(vec![status(ResourceState::Free, None)]);
        assert!(node.take_heartbeat_resources(&[]));
        assert!(node.resources.is_empty());
    }
}
