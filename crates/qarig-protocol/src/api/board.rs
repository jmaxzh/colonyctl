use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::views::{JobView, NodeView, StepView, TaskView};
use crate::Timestamp;
use crate::ids::NodeName;

/// A fresh one-time board login link: `POST /api/v1/board/login-links` (API token only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BoardLoginLink {
    /// `http://127.0.0.1:<port>/board/login?code=<code>`: single use, valid for 10 minutes.
    pub url: String,
}

/// How many days without activity a task stays in the snapshot.
pub const BOARD_TASK_DAYS: u32 = 3;

/// How many finished jobs per task the snapshot carries (besides all unfinished ones).
pub const BOARD_FINISHED_JOBS_PER_TASK: usize = 3;

/// Everything the board shows: `GET /api/v1/board`, and the first event of every
/// server-sent-events connection.
///
/// The snapshot holds the tasks that have unfinished jobs or activity in the last
/// [`BOARD_TASK_DAYS`] days, and for each of them its unfinished jobs plus its latest
/// [`BOARD_FINISHED_JOBS_PER_TASK`] finished ones. Task counts cover all jobs. Older
/// tasks ("Earlier") are paged with `GET /api/v1/tasks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct BoardSnapshot {
    /// When the snapshot was taken (hub clock).
    pub generated_at: Timestamp,
    /// `[hub] quiet_after_s`, for display.
    pub quiet_after_s: u64,
    /// Counts for the top bar, over all jobs.
    pub counts: BoardCounts,
    /// The tasks described above.
    pub tasks: Vec<TaskView>,
    /// Their jobs, as described above.
    pub jobs: Vec<JobView>,
    /// All nodes.
    pub nodes: Vec<NodeView>,
    /// Set while the hub assigns no new work to any node because it waits to reconcile
    /// with nodes that showed that it lost state (for example after a restore from a
    /// backup); `null` otherwise.
    pub hub_paused: Option<HubPause>,
    /// Why the hub refuses files that nodes upload (raw output, transcripts, telemetry);
    /// empty while it takes them.
    pub storage_warnings: Vec<StorageWarning>,
}

/// A limit that keeps the hub from storing files of nodes. Jobs run on and their steps, usage
/// and results arrive; the nodes keep the files and the hub asks for them again once it has
/// room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct StorageWarning {
    /// Which limit.
    pub kind: StorageWarningKind,
    /// The node whose files are refused, for `node_limit`.
    pub node: Option<NodeName>,
    /// For `disk_low` the free bytes, for `node_limit` the bytes stored for the node.
    pub bytes: u64,
    /// The limit `bytes` crossed.
    pub limit: u64,
}

/// A storage limit of the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StorageWarningKind {
    /// The hub's disk has less free space than it keeps.
    DiskLow,
    /// The files stored for one node reached the limit per node.
    NodeLimit,
}

/// Why the hub assigns no new work to any node: these nodes showed at their connection that
/// the hub lost state (`docs/protocol.md` §7.1), and it has not reconciled with them yet.
/// The hub stops waiting for a node once it has reconciled with it, or once the node
/// stayed offline beyond `[hub] lost_after_s` and its running attempts ended as `lost`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct HubPause {
    /// The nodes the hub waits for, in the order they showed the loss.
    pub nodes: Vec<NodeName>,
    /// Since when the hub pauses: when the first of them showed the loss (hub clock).
    pub since: Timestamp,
}

/// Counts for the board's top bar, over all jobs (not only those in the snapshot).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct BoardCounts {
    /// Running jobs (including quiet ones).
    pub running: u32,
    /// Running jobs that are quiet.
    pub quiet: u32,
    /// Queued jobs.
    pub queued: u32,
    /// Jobs that finished in the last 24 hours (hub clock) with an outcome other than
    /// `completed` and `stopped`, or with verdict `failed`.
    pub failed_today: u32,
}

/// One server-sent event on `GET /api/v1/events`, tagged by `type`. The SSE `event`
/// field carries the same tag and `data` the JSON object. Every connection starts with
/// `snapshot`; after that, updates replace the object with the same id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
#[allow(
    clippy::large_enum_variant,
    reason = "messages are built once and serialised immediately; boxing buys nothing"
)]
pub enum BoardEvent {
    /// The full state.
    Snapshot {
        /// The state.
        snapshot: BoardSnapshot,
    },
    /// A job was created or changed.
    Job {
        /// The job.
        job: JobView,
    },
    /// A task was created or changed.
    Task {
        /// The task.
        task: TaskView,
    },
    /// A node changed.
    Node {
        /// The node.
        node: NodeView,
    },
    /// A new step of the job given as `?job=` on the stream.
    Step {
        /// The step.
        step: StepView,
    },
    /// The top-bar counts changed.
    Counts {
        /// The counts.
        counts: BoardCounts,
    },
}

impl BoardEvent {
    /// The SSE `event` name (the same as the `type` tag).
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::Snapshot { .. } => "snapshot",
            Self::Job { .. } => "job",
            Self::Task { .. } => "task",
            Self::Node { .. } => "node",
            Self::Step { .. } => "step",
            Self::Counts { .. } => "counts",
        }
    }
}
