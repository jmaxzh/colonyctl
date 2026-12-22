//! The hub's shared state: the database connection, the live view of connected nodes,
//! change notifications for the board stream and waiters, and the scheduler's wake-up.
//!
//! Lock order: the database before `nodes`; code holding `nodes` never touches the
//! database. Database work runs in short synchronous sections; everything that must
//! happen after a commit (board events, frames to nodes, waking waiters and the
//! scheduler) is collected in [`Effects`] and applied once the transaction committed.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use colonyctl_protocol::Sha256Digest;
use colonyctl_protocol::api::{ApiError, ErrorDetail, WaitingFor};
use colonyctl_protocol::config::HubConfig;
use colonyctl_protocol::node::auth::{AccountHmacKey, BlobToken};
use colonyctl_protocol::node::{HubFrame, Rejected, ResourceStatus};
use colonyctl_protocol::usage::RateLimitSnapshot;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::{Notify, broadcast, mpsc, watch};

use crate::keys::NodeKeys;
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
    /// A job finished: wake waiters.
    pub finished: bool,
    /// Something changed that may allow new assignments.
    pub kick: bool,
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
    /// Whether the first reconciliation of this connection is done (new work waits for
    /// it).
    pub ready: bool,
    /// When the connection authenticated (hub clock).
    pub online_since_ms: i64,
    /// Lease epochs this connection was already sent `stop_job (lease_revoked)` for.
    pub revoked_sent: HashSet<u64>,
}

/// What the hub knows about a node beyond the database.
#[derive(Debug, Default)]
pub(crate) struct NodeLive {
    /// The connection, when online.
    pub conn: Option<ConnInfo>,
    /// Since when the node is offline (hub clock); counts towards `lost_after_s`.
    pub offline_since_ms: i64,
    /// When the latest heartbeat or probe result arrived (hub clock).
    pub last_heartbeat_ms: i64,
    /// When the attempts the node reports were last reconciled with the hub's (hub
    /// clock; protocol §7.2). A job a node rejected with `stale_epoch` waits for this.
    pub reconciled_at_ms: i64,
    /// Resource states from the latest heartbeat.
    pub resources: Vec<ResourceStatus>,
    /// Quotas from the latest heartbeat.
    pub rate_limits: Vec<RateLimitSnapshot>,
    /// Whether the node is draining.
    pub draining: bool,
}

impl NodeLive {
    /// Whether the node is connected.
    pub(crate) fn online(&self) -> bool {
        self.conn.is_some()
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
    db: Mutex<Connection>,
    /// The API token (64 hex characters).
    pub api_token: String,
    /// The account HMAC key (sent in `welcome` from protocol 1.1 on).
    #[allow(dead_code, reason = "sent in welcome from protocol 1.1 (M1b)")]
    pub account_hmac_key: AccountHmacKey,
    /// The derived node keys.
    pub node_keys: NodeKeys,
    /// Live node state by name.
    pub nodes: Mutex<HashMap<String, NodeLive>>,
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
            db: Mutex::new(parts.db),
            api_token: parts.api_token,
            account_hmac_key: parts.account_hmac_key,
            node_keys: parts.node_keys,
            nodes: Mutex::new(HashMap::new()),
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
            next_conn: AtomicU64::new(1),
        }
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>, Fail> {
        self.db
            .lock()
            .map_err(|_| Fail::Other("the database lock is poisoned".to_owned()))
    }

    /// Runs `f` in an immediate transaction, commits, then applies the effects.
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

    /// Applies effects collected during a committed transaction.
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
        for (node, frame) in fx.frames {
            self.send_frame(&node, frame);
        }
        if fx.finished {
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
    /// are never queued, protocol §7).
    pub(crate) fn send_frame(&self, node: &str, frame: HubFrame) {
        if let Ok(nodes) = self.nodes.lock()
            && let Some(conn) = nodes.get(node).and_then(|n| n.conn.as_ref())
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

/// Waits until `rx` turns `true`.
pub(crate) async fn wait_shutdown(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|down| *down).await;
}
