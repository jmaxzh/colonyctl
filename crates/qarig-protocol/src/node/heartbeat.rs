use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::commands::JobKey;
use super::handshake::RuntimeInfo;
use crate::Timestamp;
use crate::ids::{AttemptNo, BootId, JobId, LeaseEpoch, ResourceName, SessionId};
use crate::usage::RateLimitSnapshot;

/// The node's periodic state report. Latest-only: never written to the outbox, never
/// resent; a heartbeat that cannot be sent is replaced by the next one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Heartbeat {
    /// The node's clock when sending. The hub estimates clock skew from it.
    pub node_time: Timestamp,
    /// The node's current boot.
    pub boot_id: BootId,
    /// Attempts the node is executing or has not finished reporting. The hub compares
    /// them with its desired state (reconciliation).
    pub running: Vec<RunningAttempt>,
    /// The state of every declared resource.
    pub resources: Vec<ResourceStatus>,
    /// Free bytes on the disk holding the node's data directory.
    pub free_disk_bytes: Option<u64>,
    /// Agent account quotas seen on the node.
    pub rate_limits: Vec<RateLimitSnapshot>,
    /// The outbox backlog.
    pub outbox: OutboxStats,
    /// Whether the node is draining (finishing its attempts, taking no new ones).
    pub draining: bool,
}

/// An attempt as the node sees it. The node owns these facts; on disagreement they win
/// over the hub's records. The hub compares an attempt only with what it assigned to
/// this node, matching `job`, `attempt` and `leaseEpoch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunningAttempt {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch the attempt was started with.
    pub lease_epoch: LeaseEpoch,
    /// The key of the attempt's job, as `start_job` gave it (protocol 1.2). Left out for an
    /// attempt that came without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_key: Option<JobKey>,
    /// Where the attempt is.
    pub phase: AttemptPhase,
    /// The agent's root process, once spawned.
    pub process: Option<ProcessIdentity>,
    /// The agent session, once known.
    pub session_id: Option<SessionId>,
    /// Whether a stop was requested.
    pub stop_requested: bool,
}

/// Where an attempt is on the node, in this order: `preparing` → `launching` → `running`
/// (→ `stopping`) → `ended`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AttemptPhase {
    /// `start_job` was received and the node prepares the attempt: re-probing resources,
    /// fetching bundles, preparing the working directory, computing the launch plan and
    /// resolving secrets. Nothing runs yet. The attempt can still be rejected
    /// (`job_rejected`) or, on `stop_job`, ended without starting (`job_finished` with
    /// outcome `stopped` and `exit.end = not_started`). Not persisted: after a node crash
    /// it is forgotten, and the hub sends `start_job` again on the next connection.
    Preparing,
    /// `launching(job, attempt, lease_epoch)` and `job_accepted` are committed in one
    /// transaction; the process may or may not exist. After this point only `job_started`
    /// and `job_finished` follow, never `job_rejected`. After a node crash an attempt in
    /// this phase is reported `lost` once its process tree is confirmed gone.
    Launching,
    /// The agent process runs.
    Running,
    /// A stop is in progress.
    Stopping,
    /// The process tree is gone; `job_finished` is in the outbox but not yet
    /// acknowledged.
    Ended,
}

/// Identifies a process across pid reuse: the pid plus the process start time. Only
/// comparable within one boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProcessIdentity {
    /// The process id.
    pub pid: u32,
    /// The platform's process start time, compared for equality only: Windows
    /// `FILETIME` (100 ns since 1601), Linux start time in clock ticks since boot, macOS
    /// microseconds since the Unix epoch.
    pub start_time: u64,
}

/// The state of an exclusive resource. The node is authoritative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResourceStatus {
    /// The resource.
    pub name: ResourceName,
    /// Its state.
    pub state: ResourceState,
    /// The job holding it, when `held`.
    pub held_by: Option<JobId>,
    /// Whether it is `busy` because the machine's screen is locked, or another user's desktop
    /// is shown (protocol 1.7): somebody has to unlock it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// Probe output or an explanation.
    pub detail: Option<String>,
    /// When it was last probed (node clock).
    pub checked_at: Timestamp,
}

/// The state of an exclusive resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResourceState {
    /// Present and free.
    Free,
    /// Held by a qarig job.
    Held,
    /// In use outside qarig (for example by the machine's owner).
    Busy,
    /// Not present (for example the phone is unplugged).
    Missing,
    /// Not probed yet, or the probe failed.
    Unknown,
}

/// The outbox backlog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OutboxStats {
    /// Events not yet acknowledged.
    pub pending_events: u64,
    /// Their size in bytes.
    pub pending_bytes: u64,
    /// Node time of the oldest unacknowledged event.
    pub oldest_pending: Option<Timestamp>,
    /// Events replaced by `dropped` markers since the node started.
    pub dropped_events: u64,
}

/// The answer to a `probe` command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    /// The `probeId` of the command.
    pub probe_id: u64,
    /// The probed resources.
    pub resources: Vec<ResourceStatus>,
    /// The detected runtimes, if requested.
    pub runtimes: Vec<RuntimeInfo>,
}
