//! Hub commands. Commands are not queued or replayed: on a new connection, the hub
//! re-sends whatever differs from its desired state after comparing it with the attempts
//! the node reports (ADR 0013). Within one connection the WebSocket delivers every
//! command in order, so nothing is re-sent because of a heartbeat. Every job command
//! carries the job, the attempt number and the lease epoch; nodes reject stale ones.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use super::ProtocolVersion;
use super::auth::ParseAuthError;
use super::blob::BlobRef;
use super::handshake::PauseReason;
use crate::domain::{AgentDefSnapshot, CheckSpec, JobFile, WorkspaceSpec};
use crate::ids::{AttemptNo, JobId, LeaseEpoch, MessageId, ResourceName, TaskId};
use crate::usage::TokenCounts;

/// Start an attempt. The node prepares it (phase `preparing`: re-probes the listed
/// resources, fetches the bundles, prepares the working directory, computes the launch
/// plan and resolves secrets) and answers with `job_rejected`, or commits `launching`
/// together with `job_accepted`.
///
/// Before parsing, the node verifies the snapshot's hash on the JSON as received
/// ([`crate::domain::AgentDefSnapshot::verify_received`]). A repeated `start_job` for the
/// same job, attempt and lease epoch changes nothing: while the attempt is being prepared
/// or runs, the node ignores it; once it has ended, the node sends the attempt's
/// `job_finished` again (with a new sequence number) so a hub that lost it learns the
/// end. An attempt is never started twice. The encoded frame is at most
/// [`super::limits::MAX_FRAME_BYTES`]; the hub refuses a dispatch that would exceed it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartJob {
    /// The job.
    pub job: JobId,
    /// The job's task.
    pub task: TaskId,
    /// The attempt to start.
    pub attempt: AttemptNo,
    /// The lease epoch of this assignment.
    pub lease_epoch: LeaseEpoch,
    /// Which job this is, whatever its number (protocol 1.2): a hub restored from a backup
    /// can give a job id out twice. The node keeps it and reports it with the attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_key: Option<JobKey>,
    /// The definition snapshot.
    pub agent: AgentDefSnapshot,
    /// How to prepare the working directory.
    pub workspace: WorkspaceSpec,
    /// The prompt, passed to the agent on stdin (at most
    /// [`super::limits::MAX_PROMPT_BYTES`]).
    pub prompt: String,
    /// What the job has to find out, one by one (protocol 1.3). The node gives the agent a
    /// tool to report each result. Only nodes that say they do (`NodeInfo.checks`) get such a
    /// job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<CheckSpec>,
    /// Blobs the node must have before starting (skill bundles), fetched from the blob
    /// endpoint.
    pub bundles: Vec<BlobRef>,
    /// Resources the attempt holds while it runs.
    pub resources: Vec<ResourceName>,
    /// The job's timeout in seconds, counted by the node from process start. The hub
    /// enforces it too.
    pub timeout_s: Option<u64>,
    /// How long the agent may wait for an answer to a question of its own, in seconds
    /// (protocol 1.4). `None` or 0: it cannot ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_wait_s: Option<u32>,
    /// The earlier attempt on this node whose work the job continues (protocol 1.4): it runs in
    /// that attempt's directory. Only nodes that say they do (`NodeInfo.continues`) get such a
    /// job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<ContinueFrom>,
    /// The code to check out in the job's worktree instead of a `ref` (protocol 1.5). Only
    /// nodes that say they take it (`NodeInfo.files`) get such a job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<CodeBundle>,
    /// Files and directories to put into the job's worktree, fetched from the blob endpoint
    /// (protocol 1.5). Only nodes that say they take them (`NodeInfo.files`) get such a job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<JobFile>,
}

/// A commit that is not on the repository's remote (protocol 1.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodeBundle {
    /// The commit to check out (its full id).
    pub commit: String,
    /// The commit that was checked out where the code comes from: `commit` itself, or its
    /// parent when there were uncommitted changes.
    pub base: String,
    /// The commits the bundle builds on, which the node gets from the remote.
    pub requires: Vec<String>,
    /// The git bundle, which holds the commit as [`crate::domain::SNAPSHOT_REF`].
    pub bundle: BlobRef,
}

/// An ended attempt that a job continues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContinueFrom {
    /// Its job.
    pub job: JobId,
    /// Its number.
    pub attempt: AttemptNo,
    /// Its lease epoch: what the node knows it by.
    pub lease_epoch: LeaseEpoch,
    /// Its job's key.
    #[serde(default)]
    pub job_key: Option<JobKey>,
    /// Start a new agent session in the same directory, instead of a copy of the earlier one
    /// that knows what was said and done.
    #[serde(default)]
    pub new_session: bool,
    /// Check out this branch, tag or commit first (worktrees of qarig's only).
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// The cumulative tokens of the session so far, which a runtime that goes on counting from
    /// there includes in its totals.
    #[serde(default)]
    pub usage: Option<TokenCounts>,
}

/// A message for the agent of a running attempt, or the answer to its question (protocol 1.4).
/// The node takes each message once, by its id, and answers with `message_result` events. It is
/// never sent again: what did not arrive is reported to whoever sent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobMessage {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// Its lease epoch.
    pub lease_epoch: LeaseEpoch,
    /// The message.
    pub message: MessageId,
    /// The question it answers; `None` for a message of the sender's own accord.
    #[serde(default)]
    pub question: Option<u32>,
    /// The text, at most [`super::limits::MAX_MESSAGE_BYTES`].
    pub text: String,
}

/// The random identity of a job (protocol 1.2), given to it at dispatch: 128 bits, written
/// as 32 lowercase hexadecimal characters. Only the hub and the nodes that got the job know
/// it, so reporting it shows that an attempt is really of this job; `Debug` leaves it out.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobKey([u8; 16]);

impl JobKey {
    /// A fresh key from the operating system's CSPRNG.
    pub fn random() -> Self {
        let mut bytes = [0u8; 16];
        rand::fill(&mut bytes[..]);
        Self(bytes)
    }

    /// Wraps raw bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The key as 32 lowercase hexadecimal characters.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for JobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JobKey(<redacted>)")
    }
}

impl FromStr for JobKey {
    type Err = ParseAuthError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut bytes = [0u8; 16];
        if text.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(ParseAuthError("job key"));
        }
        hex::decode_to_slice(text, &mut bytes).map_err(|_| ParseAuthError("job key"))?;
        Ok(Self(bytes))
    }
}

impl Serialize for JobKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for JobKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

impl JsonSchema for JobKey {
    fn schema_name() -> Cow<'static, str> {
        "JobKey".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{32}$",
            "description": "The random identity of a job, given to it at dispatch. Not shown to anyone but the nodes that get the job."
        })
    }
}

/// Stop an attempt: interrupt the agent, then end its process tree after the grace
/// period. The node answers with `job_finished`. An attempt that is still being prepared
/// is cancelled and finishes as `stopped` with `exit.end = not_started` (never with
/// `job_rejected`). A `stop_job` for an attempt the node does not know at all, or for an
/// older lease epoch, is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StopJob {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the assignment.
    pub lease_epoch: LeaseEpoch,
    /// Why.
    pub reason: StopReason,
    /// How long to wait after the interrupt before ending the process tree, in seconds.
    pub grace_s: u32,
}

/// Why a stop was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopReason {
    /// A person or an orchestrator asked.
    Requested,
    /// The job's timeout expired.
    Timeout,
    /// The hub no longer wants this attempt (for example after a lease was revoked).
    LeaseRevoked,
}

/// Upload attachments of an attempt as blobs and report them with `artifact` events.
/// Ignored for an attempt with another lease epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Collect {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the attempt.
    pub lease_epoch: LeaseEpoch,
    /// What to upload.
    pub items: Vec<CollectItem>,
}

/// Something `collect` can ask for. A node skips items it does not know
/// ([`CollectItem::Unknown`]) and uploads the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CollectItem {
    /// The raw output archive (`protocol.ndjson`).
    RawOutput,
    /// The agent's native transcript (M1b). The node only uploads a file inside the
    /// runtime's session directory that is not a credential file.
    Transcript,
    /// The raw OpenTelemetry requests the node's receiver archived for the attempt
    /// (protocol 1.1), uploaded as an `otel` artifact.
    Otel,
    /// The files the agent showed as evidence that the hub does not have (protocol 1.3),
    /// uploaded as `file` artifacts.
    Files,
    /// An item of a later version. Only received, never sent: the node skips it and
    /// still uploads the items it knows.
    #[serde(other)]
    Unknown,
}

impl CollectItem {
    /// Every item, in the order the hub asks for them.
    pub const ALL: [CollectItem; 4] = [Self::RawOutput, Self::Transcript, Self::Otel, Self::Files];

    /// The protocol version that introduced the item. The hub asks a node only for items
    /// the negotiated version defines. [`CollectItem::Unknown`], which is never sent, gets
    /// a version above every real one.
    pub const fn introduced_in(self) -> ProtocolVersion {
        match self {
            Self::RawOutput | Self::Transcript => ProtocolVersion::new(1, 0),
            Self::Otel => ProtocolVersion::new(1, 1),
            Self::Files => ProtocolVersion::new(1, 3),
            Self::Unknown => ProtocolVersion::new(u16::MAX, u16::MAX),
        }
    }

    /// The artifact kind the node reports for the item. [`CollectItem::Unknown`] is never
    /// sent and has no artifact of its own; it maps to [`super::ArtifactKind::File`] only so
    /// that the function is total.
    pub const fn artifact_kind(self) -> super::ArtifactKind {
        match self {
            Self::RawOutput => super::ArtifactKind::RawOutput,
            Self::Transcript => super::ArtifactKind::Transcript,
            Self::Otel => super::ArtifactKind::Otel,
            Self::Files | Self::Unknown => super::ArtifactKind::File,
        }
    }
}

/// Re-probe resources and runtimes now. Answered with a `probe_result` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Probe {
    /// Echoed in the answer.
    pub probe_id: u64,
    /// The resources to probe; empty means all.
    pub resources: Vec<ResourceName>,
    /// Whether to detect runtimes again.
    pub runtimes: bool,
}

/// Settings the hub changes while connected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeSettings {
    /// Whether the hub assigns new work to this node now.
    pub accepts_new_work: bool,
    /// Why new work is paused, when it is.
    pub paused_reason: Option<PauseReason>,
    /// How often the node sends heartbeats, in seconds.
    pub heartbeat_interval_s: u32,
}
