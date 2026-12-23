//! Node events, the outbox envelope and acknowledgements (ADR 0013).
//!
//! The node commits every event to its SQLite outbox before sending it. Each event gets
//! the next sequence number of the node's stream. The hub inserts events with
//! `UNIQUE(node, stream_id, seq)` and acknowledges cumulatively after commit.
//!
//! Events are sent exactly as they were committed, whatever hub version they reach. A
//! single event never stops the stream: the hub stores an event it cannot read or apply
//! ([`NodeEvent::Invalid`], constraint violations) as raw JSON, acknowledges it like any
//! other and raises a notice (`docs/protocol.md` §6.4).

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use ts_rs::TS;

use super::blob::BlobRef;
use super::heartbeat::ProcessIdentity;
use crate::Timestamp;
use crate::domain::{Outcome, VerdictReport};
use crate::ids::{
    ArtifactName, AttemptNo, BootId, Generation, JobId, LeaseEpoch, Seq, SessionId, StreamId,
    TurnId,
};
use crate::steps::Step;
use crate::usage::{CumulativeUsage, RateLimitSnapshot, UsageRecord};

/// Events from the outbox. Within a batch, events may be in any sequence order (lifecycle
/// events are sent before older telemetry and output). A batch holds at most
/// [`super::limits::MAX_EVENTS_PER_BATCH`] events and its encoded frame at most
/// [`super::limits::MAX_FRAME_BYTES`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventBatch {
    /// The stream, as announced in `hello`.
    pub stream_id: StreamId,
    /// The generation, as announced in `hello`.
    pub generation: Generation,
    /// At most [`super::limits::MAX_EVENTS_PER_BATCH`] events.
    pub events: Vec<EventEnvelope>,
}

/// One event with its stream position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventEnvelope {
    /// The event's sequence number in the stream.
    pub seq: Seq,
    /// When the event happened (node clock).
    pub node_time: Timestamp,
    /// The node's boot when the event happened.
    pub boot_id: BootId,
    /// Where the event was first committed, when the node moved it from an earlier stream
    /// to this one (after `stale_stream` or `stale_generation`). The hub ignores a moved
    /// event it already has under its original position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<StreamPosition>,
    /// The event.
    pub event: NodeEvent,
}

/// A position in a node's event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StreamPosition {
    /// The stream.
    pub stream_id: StreamId,
    /// The sequence number in it.
    pub seq: Seq,
}

/// Cumulative acknowledgement: the hub has committed every event of the stream with
/// `seq <= uptoSeq`. The node deletes them from its outbox (in chunks). Acks for another
/// stream or generation are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Ack {
    /// The stream.
    pub stream_id: StreamId,
    /// The generation of the connection.
    pub generation: Generation,
    /// Every event up to and including this sequence number is committed.
    pub upto_seq: Seq,
}

/// A node event: one the receiver knows, an unknown kind, or a known kind that does not
/// match its schema. The last two are preserved as raw JSON so the hub can store them
/// instead of rejecting the batch they came in.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeEvent {
    /// A kind this version knows.
    Known(KnownEvent),
    /// A kind this version does not know.
    Unknown(UnknownEvent),
    /// A kind this version knows (or no `kind` at all), but the event does not match its
    /// schema, for example because a newer node used an enum value this version lacks.
    /// Only produced when receiving; the hub stores it unapplied with the error.
    Invalid(InvalidEvent),
}

/// An event that could not be read.
#[derive(Debug, Clone, PartialEq)]
pub struct InvalidEvent {
    /// The value of its `kind` field; empty if it has none.
    pub kind: String,
    /// The whole event as received. Serialised back unchanged.
    pub raw: serde_json::Value,
    /// Why it could not be read.
    pub error: String,
}

/// An event of an unknown kind.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownEvent {
    /// The value of its `kind` field.
    pub kind: String,
    /// The whole event object as received, including `kind`. Serialised back unchanged.
    pub raw: serde_json::Value,
}

impl NodeEvent {
    /// The event's `kind`.
    pub fn kind(&self) -> &str {
        match self {
            Self::Known(event) => event.kind(),
            Self::Unknown(event) => &event.kind,
            Self::Invalid(event) => &event.kind,
        }
    }

    /// The event's class; unknown kinds count as output, invalid events keep the class of
    /// their kind.
    pub fn class(&self) -> EventClass {
        match self {
            Self::Known(event) => event.class(),
            Self::Unknown(_) => EventClass::Output,
            Self::Invalid(event) => KnownEvent::class_of(&event.kind).unwrap_or(EventClass::Output),
        }
    }
}

impl From<KnownEvent> for NodeEvent {
    fn from(event: KnownEvent) -> Self {
        Self::Known(event)
    }
}

impl Serialize for NodeEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(event) => event.serialize(serializer),
            Self::Unknown(event) => event.raw.serialize(serializer),
            Self::Invalid(event) => event.raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for NodeEvent {
    /// Any JSON value is accepted, so one event never fails the batch it came in: a
    /// known kind that parses is `Known`, another kind `Unknown`, anything else
    /// `Invalid`.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(kind) = raw.get("kind").and_then(serde_json::Value::as_str) else {
            return Ok(Self::Invalid(InvalidEvent {
                kind: String::new(),
                raw,
                error: "the event has no string `kind`".to_owned(),
            }));
        };
        let kind = kind.to_owned();
        if !KnownEvent::KINDS.contains(&kind.as_str()) {
            return Ok(Self::Unknown(UnknownEvent { kind, raw }));
        }
        match KnownEvent::deserialize(&raw) {
            Ok(event) => Ok(Self::Known(event)),
            Err(error) => Ok(Self::Invalid(InvalidEvent {
                kind,
                raw,
                error: error.to_string(),
            })),
        }
    }
}

impl JsonSchema for NodeEvent {
    fn schema_name() -> Cow<'static, str> {
        "NodeEvent".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let known = generator.subschema_for::<KnownEvent>();
        json_schema!({
            "description": "A node event. Receivers keep events of unknown kinds as raw JSON.",
            "anyOf": [
                known,
                {
                    "description": "An event of a kind this version does not define.",
                    "type": "object",
                    "required": ["kind"],
                    "properties": {
                        "kind": { "type": "string", "not": { "enum": KnownEvent::KINDS } }
                    }
                }
            ]
        })
    }
}

/// How an event is prioritised in the outbox.
///
/// Sending order: `lifecycle` before `telemetry` before `output`. When the backlog
/// exceeds its limit, the node replaces `telemetry` events with `dropped` markers first,
/// then cuts `output` bodies down to summaries; `lifecycle` events are never dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventClass {
    /// Job lifecycle and artifacts: needed to keep state and leases right.
    Lifecycle,
    /// Usage, rate limits, OpenTelemetry, notices.
    Telemetry,
    /// Steps (agent output).
    Output,
}

/// Events this version knows, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum KnownEvent {
    /// The node took the attempt and committed `launching`.
    JobAccepted(JobAccepted),
    /// The node refused the attempt before accepting it; what the hub does depends on
    /// the reason ([`RejectReason::handling`]).
    JobRejected(JobRejected),
    /// The agent process started.
    JobStarted(JobStarted),
    /// A step of the attempt.
    Step(StepEvent),
    /// Usage of one API request.
    Usage(UsageEvent),
    /// Cumulative usage totals, for reconciliation.
    UsageTotals(UsageTotalsEvent),
    /// A quota snapshot.
    RateLimit(RateLimitEvent),
    /// OpenTelemetry data (opaque until M1b).
    Otel(OtelEvent),
    /// A blob was uploaded for an attempt.
    Artifact(ArtifactEvent),
    /// The attempt ended and its process tree is confirmed gone.
    JobFinished(JobFinished),
    /// A warning or note from the node.
    Notice(NoticeEvent),
    /// Marker left where the node dropped an event under backlog pressure.
    Dropped(DroppedEvent),
    /// A turn of the agent session ended.
    TurnEnded(TurnEndedEvent),
}

impl KnownEvent {
    /// Every `kind` value of this enum.
    pub const KINDS: &'static [&'static str] = &[
        "job_accepted",
        "job_rejected",
        "job_started",
        "step",
        "usage",
        "usage_totals",
        "rate_limit",
        "otel",
        "artifact",
        "job_finished",
        "notice",
        "dropped",
        "turn_ended",
    ];

    /// The event's `kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::JobAccepted(_) => "job_accepted",
            Self::JobRejected(_) => "job_rejected",
            Self::JobStarted(_) => "job_started",
            Self::Step(_) => "step",
            Self::Usage(_) => "usage",
            Self::UsageTotals(_) => "usage_totals",
            Self::RateLimit(_) => "rate_limit",
            Self::Otel(_) => "otel",
            Self::Artifact(_) => "artifact",
            Self::JobFinished(_) => "job_finished",
            Self::Notice(_) => "notice",
            Self::Dropped(_) => "dropped",
            Self::TurnEnded(_) => "turn_ended",
        }
    }

    /// The event's class.
    pub fn class(&self) -> EventClass {
        match self {
            Self::JobAccepted(_)
            | Self::JobRejected(_)
            | Self::JobStarted(_)
            | Self::Artifact(_)
            | Self::JobFinished(_)
            | Self::Dropped(_) => EventClass::Lifecycle,
            Self::Usage(_)
            | Self::UsageTotals(_)
            | Self::RateLimit(_)
            | Self::Otel(_)
            | Self::Notice(_) => EventClass::Telemetry,
            Self::Step(_) | Self::TurnEnded(_) => EventClass::Output,
        }
    }

    /// The class of a known kind, or `None` for a kind this version does not know.
    pub fn class_of(kind: &str) -> Option<EventClass> {
        Some(match kind {
            "job_accepted" | "job_rejected" | "job_started" | "artifact" | "job_finished"
            | "dropped" => EventClass::Lifecycle,
            "usage" | "usage_totals" | "rate_limit" | "otel" | "notice" => EventClass::Telemetry,
            "step" | "turn_ended" => EventClass::Output,
            _ => return None,
        })
    }
}

/// The node took the attempt: `launching` was committed in the same transaction as this
/// event, after preparation succeeded. From here on only `job_started` and
/// `job_finished` follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobAccepted {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch from `start_job`.
    pub lease_epoch: LeaseEpoch,
}

/// The node refused the attempt while preparing it, before `job_accepted`. Nothing was
/// started and nothing will be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobRejected {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch from `start_job`.
    pub lease_epoch: LeaseEpoch,
    /// Why.
    pub reason: RejectReason,
    /// Details for people, at most [`super::limits::MAX_EVENT_TEXT_BYTES`].
    pub detail: Option<String>,
    /// Whether `detail` was cut.
    #[serde(default)]
    pub truncated: bool,
}

/// What the hub does with a rejected attempt (`docs/protocol.md` §7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RejectHandling {
    /// Temporary: the job goes back to the queue, and the hub does not offer it to this
    /// node again until the node's next heartbeat or probe result; from the second such
    /// rejection by the node in a row, also not before a wait of 15 s that doubles with
    /// each further one, at most 10 minutes.
    RetryLater,
    /// Lasting for this node: the job goes back to the queue but is not offered to this
    /// node again until its `node_info` changes. When no eligible node remains, the job
    /// finishes as `infra_error` with the error `<reason>: <detail>`.
    ExcludeNode,
    /// The hub's view is older than the node's: no requeue; the hub reconciles with the
    /// node (`reconciling`) before it assigns the job again.
    Reconcile,
}

/// Why a node refused an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RejectReason {
    /// A required resource is held or in use outside colonyctl.
    ResourceBusy,
    /// A required resource is not present.
    ResourceMissing,
    /// The runtime is not installed or not working, or cannot run the job where the node
    /// runs now (Codex's sandbox in Windows session 0).
    RuntimeUnavailable,
    /// The runtime is not logged in.
    RuntimeNotLoggedIn,
    /// The node's policy forbids the runtime, the permission level, an MCP command or an
    /// inline definition.
    PolicyDenied,
    /// The runtime cannot honour an option of the definition (for example an effort
    /// value); refused rather than approximated.
    UnsupportedOption,
    /// The lease epoch is older than one the node knows for this job.
    StaleEpoch,
    /// The node runs `max_parallel` attempts already.
    Capacity,
    /// The node is draining.
    Draining,
    /// The working directory cannot be prepared.
    WorkspaceUnavailable,
    /// The data directory's disk is above its watermark.
    DiskFull,
    /// The command is malformed (for example a snapshot whose hash does not match), or a
    /// secret the definition refers to is not available on the node.
    InvalidRequest,
    /// A reason of a later version. Only received, never sent; handled like
    /// [`RejectHandling::ExcludeNode`].
    #[serde(other)]
    Unknown,
}

impl JsonSchema for RejectReason {
    fn schema_name() -> Cow<'static, str> {
        "RejectReason".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        super::open_enum_schema(
            "Why a node refused an attempt. Receivers treat reasons they do not know as lasting for that node.",
            &[
                "resource_busy",
                "resource_missing",
                "runtime_unavailable",
                "runtime_not_logged_in",
                "policy_denied",
                "unsupported_option",
                "stale_epoch",
                "capacity",
                "draining",
                "workspace_unavailable",
                "disk_full",
                "invalid_request",
            ],
        )
    }
}

impl RejectReason {
    /// What the hub does with an attempt rejected for this reason.
    pub fn handling(self) -> RejectHandling {
        match self {
            Self::ResourceBusy | Self::Capacity | Self::Draining | Self::DiskFull => {
                RejectHandling::RetryLater
            }
            Self::StaleEpoch => RejectHandling::Reconcile,
            Self::ResourceMissing
            | Self::RuntimeUnavailable
            | Self::RuntimeNotLoggedIn
            | Self::PolicyDenied
            | Self::UnsupportedOption
            | Self::WorkspaceUnavailable
            | Self::InvalidRequest
            | Self::Unknown => RejectHandling::ExcludeNode,
        }
    }
}

/// The agent process started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobStarted {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// The agent session, if already known (Claude Code: chosen up front; Codex: from
    /// `thread/start`).
    pub session_id: Option<SessionId>,
    /// The agent's root process.
    pub process: ProcessIdentity,
    /// The runtime CLI's version.
    pub runtime_version: Option<String>,
    /// The prepared working directory on the node (at most
    /// [`super::limits::MAX_PATH_BYTES`]).
    pub working_directory: String,
    /// The agent's native transcript on the node (Codex: the rollout file from
    /// `thread/start`), if known. Recorded so that the transcript can be collected later
    /// (`collect`), even for attempts that ran before transcripts were uploaded.
    #[serde(default)]
    pub transcript_path: Option<String>,
    /// The model the session runs with, as the runtime reported it, if known.
    #[serde(default)]
    pub model: Option<String>,
}

/// A step of an attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StepEvent {
    /// The job.
    pub job: JobId,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// The step (carries the attempt).
    pub step: Step,
}

/// Usage of one API request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsageEvent {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// The record (`rawUsageJson` at most [`super::limits::MAX_RAW_USAGE_BYTES`]).
    pub record: UsageRecord,
}

/// Cumulative usage totals reported by the runtime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotalsEvent {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// The totals.
    pub totals: CumulativeUsage,
}

/// A quota snapshot, recorded for history (heartbeats carry only the latest).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitEvent {
    /// The job during which it was observed, if any.
    pub job: Option<JobId>,
    /// The attempt, if any.
    pub attempt: Option<AttemptNo>,
    /// The lease epoch of the attempt, if any.
    #[serde(default)]
    pub lease_epoch: Option<LeaseEpoch>,
    /// The snapshot.
    pub snapshot: RateLimitSnapshot,
}

/// OpenTelemetry data from an agent. A placeholder until M1b defines the content. The
/// node filters attributes against its allow-list before the event leaves it (account
/// ids, e-mail addresses and the like never do); the hub stores what it receives. An
/// event larger than [`super::limits::MAX_EVENT_BYTES`] becomes `dropped`; large data
/// goes through the blob endpoint as an `otel` artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OtelEvent {
    /// The job, if attributed.
    pub job: Option<JobId>,
    /// The attempt, if attributed.
    pub attempt: Option<AttemptNo>,
    /// The lease epoch of the attempt, if attributed.
    #[serde(default)]
    pub lease_epoch: Option<LeaseEpoch>,
    /// `logs`, `metrics` or `traces`.
    pub signal: String,
    /// The data.
    pub body: serde_json::Value,
}

/// A blob uploaded for an attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactEvent {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// What it is.
    pub artifact_kind: ArtifactKind,
    /// A name for people, for example `protocol.ndjson`. Never used as a file name:
    /// whoever stores the artifact names the file after its SHA-256.
    pub name: ArtifactName,
    /// The blob (`sha256`, `size`, `mediaType`).
    #[serde(flatten)]
    pub blob: BlobRef,
}

/// What an artifact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ArtifactKind {
    /// The raw output archive (`protocol.ndjson`).
    RawOutput,
    /// The agent's native transcript.
    Transcript,
    /// OpenTelemetry data.
    Otel,
    /// A file the agent produced.
    File,
}

/// The attempt ended. Sent once the process tree is confirmed gone, or, if the node could
/// not end it before its deadline, with `treeGone: false`. Releases the lease and wakes
/// waiters. Events about the attempt that arrive later are stored but change no state.
///
/// Also sent for an attempt that was stopped while it was being prepared (outcome
/// `stopped`, `exit.end = not_started`) and for one that failed after `job_accepted` but
/// before its process started (outcome `infra_error`, `exit.end = not_started`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobFinished {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// How the node saw the attempt end. The hub decides the job's outcome from it, its
    /// own deadlines and stop requests; when a stop and a finish race, this report wins
    /// and the stop request is recorded separately.
    pub outcome: Outcome,
    /// The agent's structured verdict, if requested and reported. Its summary is at most
    /// [`super::limits::MAX_EVENT_TEXT_BYTES`].
    pub verdict: Option<VerdictReport>,
    /// How the process ended, if it was started.
    pub exit: Option<ExitInfo>,
    /// Whether a stop had been requested before the end.
    pub stop_requested: bool,
    /// Duration from process start to end on the node clock, in milliseconds.
    pub duration_ms: Option<u64>,
    /// An error message for `agent_error` and `infra_error`, at most
    /// [`super::limits::MAX_EVENT_TEXT_BYTES`].
    pub error: Option<String>,
    /// Whether the process tree is confirmed gone. `false` when the node gave up ending it
    /// before its deadline (for example a process stuck in the kernel, or a group member
    /// it may not signal). The hub records the outcome as usual and raises a warning; the
    /// node keeps reporting the attempt's resources as `busy` until the remaining
    /// processes have exited. On Unix, descendants that left the process group (`setsid`)
    /// are not tracked at all.
    pub tree_gone: bool,
    /// Whether the verdict summary or `error` was cut.
    #[serde(default)]
    pub truncated: bool,
}

/// How an agent process ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExitInfo {
    /// The exit code, if the process exited.
    pub code: Option<i64>,
    /// The signal name on Unix, if it was killed by one.
    pub signal: Option<String>,
    /// Who ended it.
    pub end: ProcessEnd,
}

/// Who ended an agent process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProcessEnd {
    /// It exited by itself.
    Exited,
    /// It exited after an interrupt.
    Interrupted,
    /// The node ended its process tree (after the grace period, on timeout or on node
    /// restart).
    Killed,
    /// It never started: spawning failed, the attempt failed after `job_accepted` but
    /// before spawning, or it was stopped while being prepared.
    NotStarted,
    /// Unknown (the attempt is `lost`).
    Unknown,
}

/// A warning or note from the node (for example an unknown CLI version).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NoticeEvent {
    /// How serious.
    pub level: NoticeLevel,
    /// A machine-readable code, for example `unknown_cli_version`.
    pub code: String,
    /// A message for people, at most [`super::limits::MAX_EVENT_TEXT_BYTES`].
    pub message: String,
    /// The job concerned, if any.
    pub job: Option<JobId>,
    /// The attempt concerned, if any.
    #[serde(default)]
    pub attempt: Option<AttemptNo>,
    /// The lease epoch of that attempt, if any.
    #[serde(default)]
    pub lease_epoch: Option<LeaseEpoch>,
    /// Whether `message` was cut.
    #[serde(default)]
    pub truncated: bool,
}

/// How serious a notice is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// For information.
    Info,
    /// Something may be wrong.
    Warning,
    /// Something is wrong.
    Error,
}

/// What was dropped. Keeps the sequence number, so the stream has no gaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DroppedEvent {
    /// The dropped event's `kind`.
    pub original_kind: String,
    /// Its size in bytes.
    pub original_bytes: u64,
    /// The job it belonged to, if any.
    pub job: Option<JobId>,
    /// The attempt it belonged to, if any.
    #[serde(default)]
    pub attempt: Option<AttemptNo>,
    /// The lease epoch of that attempt, if any.
    #[serde(default)]
    pub lease_epoch: Option<LeaseEpoch>,
}

/// A turn of the agent session ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TurnEndedEvent {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// The vendor's turn id, if any (steps of the turn carry the same `turnId`).
    pub turn_id: Option<TurnId>,
    /// How it ended.
    pub status: TurnStatus,
    /// The agent's error message for failed turns, at most
    /// [`super::limits::MAX_EVENT_TEXT_BYTES`]. Untrusted text.
    pub error: Option<String>,
    /// Whether `error` was cut.
    #[serde(default)]
    pub truncated: bool,
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnStatus {
    /// The agent finished the turn.
    Completed,
    /// The turn was interrupted.
    Interrupted,
    /// The turn failed.
    Failed,
    /// The account ran out of quota.
    QuotaExhausted,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_list_matches_variants() {
        let samples = [
            KnownEvent::JobAccepted(JobAccepted {
                job: JobId::new(1),
                attempt: AttemptNo::FIRST,
                lease_epoch: LeaseEpoch::new(1),
            }),
            KnownEvent::Notice(NoticeEvent {
                level: NoticeLevel::Info,
                code: "x".into(),
                message: "y".into(),
                job: None,
                attempt: None,
                lease_epoch: None,
                truncated: false,
            }),
            KnownEvent::Dropped(DroppedEvent {
                original_kind: "otel".into(),
                original_bytes: 10,
                job: None,
                attempt: None,
                lease_epoch: None,
            }),
        ];
        for event in samples {
            let value = serde_json::to_value(&event).unwrap_or_default();
            assert_eq!(value["kind"], event.kind());
            assert!(KnownEvent::KINDS.contains(&event.kind()));
            assert_eq!(KnownEvent::class_of(event.kind()), Some(event.class()));
        }
        for kind in KnownEvent::KINDS {
            assert!(KnownEvent::class_of(kind).is_some(), "{kind}");
        }
    }

    #[test]
    fn a_malformed_event_is_kept_as_invalid() {
        let event: NodeEvent =
            serde_json::from_value(serde_json::json!({"kind": "job_finished", "job": "x"}))
                .unwrap_or_else(|e| panic!("{e}"));
        let NodeEvent::Invalid(invalid) = &event else {
            panic!("expected an invalid event: {event:?}");
        };
        assert_eq!(invalid.kind, "job_finished");
        assert_eq!(event.class(), EventClass::Lifecycle);
        let no_kind: NodeEvent =
            serde_json::from_value(serde_json::json!([1])).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            matches!(&no_kind, NodeEvent::Invalid(InvalidEvent { kind, .. }) if kind.is_empty())
        );
        assert_eq!(
            serde_json::to_value(&no_kind).unwrap_or_default(),
            serde_json::json!([1])
        );
    }

    #[test]
    fn reject_reasons_have_a_handling_and_tolerate_new_values() {
        assert_eq!(
            RejectReason::ResourceBusy.handling(),
            RejectHandling::RetryLater
        );
        assert_eq!(
            RejectReason::StaleEpoch.handling(),
            RejectHandling::Reconcile
        );
        let future: RejectReason =
            serde_json::from_str("\"gpu_too_hot\"").unwrap_or(RejectReason::ResourceBusy);
        assert_eq!(future, RejectReason::Unknown);
        assert_eq!(future.handling(), RejectHandling::ExcludeNode);
    }
}
