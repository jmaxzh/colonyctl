//! The node protocol between hub and nodes (architecture §6, ADRs 0013-0015, 0017).
//!
//! Nodes dial the hub over WebSocket on port 7601 ([`NODE_WS_PATH`]). Every message is
//! one JSON text frame with a `type` tag: [`NodeFrame`] from node to hub, [`HubFrame`]
//! from hub to node. Large payloads go through a separate content-addressed HTTP endpoint
//! on the same port ([`blob`]).
//!
//! The protocol is public and specified in `docs/protocol.md`, with JSON Schemas in
//! `docs/schemas/node-frame.json` and `docs/schemas/hub-frame.json`, so that alternative
//! transports can speak it without Rust.
//!
//! # Stable core
//!
//! The handshake frames (`hello`, `challenge`, `authenticate`, `welcome`, `rejected`), the
//! authentication transcript, `event_batch` with its envelopes, and `ack` only change
//! additively, across all major versions. A node with an incompatible major version can
//! therefore still authenticate and upload its backlog; it just receives no new work, and
//! the hub stores its events as raw JSON without applying them.
//!
//! Enumerations in stable-core frames ([`RejectCode`], [`PauseReason`]) and in the blob
//! endpoint ([`blob::BlobErrorCode`]) have an `Unknown` variant that only receivers use:
//! a value from a later version is read as `Unknown` instead of failing the frame. Senders
//! only send values the receiver's version defines.

pub mod auth;
pub mod blob;
mod commands;
mod events;
mod handshake;
mod heartbeat;

use std::fmt;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub use commands::{
    CodeBundle, Collect, CollectItem, ContinueFrom, JobKey, JobMessage, NodeSettings, Probe,
    StartJob, StopJob, StopReason,
};
pub use events::{
    Ack, ActiveMcpServer, ArtifactEvent, ArtifactKind, CheckEvidence, CheckResultEvent,
    DroppedEvent, ENV_FINGERPRINT_DOMAIN, EventBatch, EventClass, EventEnvelope, ExitInfo,
    InvalidEvent, JobAccepted, JobFinished, JobRejected, JobStarted, KnownEvent,
    MessageResultEvent, NodeEvent, NoticeEvent, NoticeLevel, OtelEvent, OtelRecord, OtelSignal,
    ProcessEnd, QuestionAnsweredEvent, QuestionEvent, RateLimitEvent, RejectHandling, RejectReason,
    SessionInfoEvent, StepEvent, StreamPosition, TurnEndedEvent, TurnStatus, UnknownEvent,
    UsageEvent, UsageSummaryEvent, UsageTotalsEvent,
};
pub use handshake::{
    Authenticate, Challenge, Hello, NodeInfo, OsInfo, PauseReason, RejectCode, Rejected, RepoInfo,
    ResourceInfo, RuntimeCapabilities, RuntimeInfo, Software, Welcome,
};
pub use heartbeat::{
    AttemptPhase, Heartbeat, OutboxStats, ProbeResult, ProcessIdentity, ResourceState,
    ResourceStatus, RunningAttempt,
};

/// The WebSocket path on the node port.
pub const NODE_WS_PATH: &str = "/v1/node";

/// The default node protocol port. The only port forwarded through SSH tunnels or exposed
/// on a LAN.
pub const DEFAULT_NODE_PORT: u16 = 7601;

/// The protocol version this crate implements.
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(1, 8);

/// Byte and count limits of the node protocol (`docs/protocol.md` §10).
pub mod limits {
    /// The largest WebSocket text frame either side sends or accepts. The hub checks the
    /// encoded `start_job` at dispatch and refuses the dispatch (`payload_too_large`)
    /// when it would be larger.
    pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
    /// How many commands (`qarig run`) a node runs at once, beside its agents' jobs.
    pub const MAX_COMMANDS: u32 = 4;
    /// The most events in one `event_batch`. Batches are also filled by size: the encoded
    /// frame stays within [`MAX_FRAME_BYTES`]. The node commits its outbox in batches of
    /// this many events or every 100 ms.
    pub const MAX_EVENTS_PER_BATCH: usize = 128;
    /// The largest event, as its serialised envelope. The node enforces it when it writes
    /// the outbox: output text is cut, an oversized telemetry event is written as a
    /// `dropped` marker, and lifecycle events cannot exceed it because their free-text
    /// fields are capped ([`MAX_EVENT_TEXT_BYTES`]). Several events always fit one frame.
    pub const MAX_EVENT_BYTES: usize = 256 * 1024;
    /// The longest free text in a lifecycle or notice event, per field: the verdict
    /// summary and `error` of `job_finished`, `job_rejected.detail`, `notice.message`,
    /// `turn_ended.error`. Longer text is cut and the event marked `truncated`.
    pub const MAX_EVENT_TEXT_BYTES: usize = 8 * 1024;
    /// The longest path carried in an event (file changes, working directory).
    pub const MAX_PATH_BYTES: usize = 4 * 1024;
    /// The most entries of a `plan` step; later entries are left out (`truncated`).
    pub const MAX_PLAN_ENTRIES: usize = 100;
    /// The longest content of one plan entry.
    pub const MAX_PLAN_ENTRY_BYTES: usize = 1024;
    /// The largest `rawUsageJson` of a usage record, serialised. A larger object is
    /// replaced by `{"truncatedBytes": <size>}`; the raw archive keeps the original.
    pub const MAX_RAW_USAGE_BYTES: usize = 16 * 1024;
    /// The largest `session_info.envFingerprintJson`, serialised. A larger object is left
    /// out and the event marked `truncated`.
    pub const MAX_ENV_FINGERPRINT_JSON_BYTES: usize = 64 * 1024;
    /// The largest prompt carried inline in `start_job`. The hub refuses larger prompts at
    /// dispatch.
    pub const MAX_PROMPT_BYTES: usize = 512 * 1024;
    /// The largest blob (attachment or skill bundle).
    pub const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    /// The largest skill bundle a node unpacks. The hub refuses to pack a larger one, so
    /// the agent's configuration fails when the hub starts and at dispatch.
    pub const MAX_SKILL_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
    /// The most files a skill bundle may hold (directories do not count).
    pub const MAX_SKILL_BUNDLE_FILES: usize = 4096;
    /// The largest body of one blob upload request.
    pub const MAX_BLOB_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
    /// The longest message to an agent, and the longest question of an agent.
    pub const MAX_MESSAGE_BYTES: usize = 32 * 1024;
    /// The longest `observation` of a check result and `description` of its evidence.
    pub const MAX_OBSERVATION_BYTES: usize = 4 * 1024;
    /// The most files shown as evidence for one result.
    pub const MAX_EVIDENCE_PER_RESULT: usize = 20;
    /// The largest file shown as evidence.
    pub const MAX_EVIDENCE_BYTES: u64 = 256 * 1024 * 1024;
    /// The most evidence of one attempt, all files together.
    pub const MAX_EVIDENCE_BYTES_PER_ATTEMPT: u64 = 512 * 1024 * 1024;
    /// How long either side waits for the next handshake frame, in seconds.
    pub const HANDSHAKE_TIMEOUT_S: u64 = 10;
    /// The most connections the hub keeps open before they authenticated; further ones
    /// are closed at once.
    pub const MAX_UNAUTHENTICATED_CONNECTIONS: usize = 16;
    /// The most handshakes the hub starts per second; further connections are closed at
    /// once.
    pub const MAX_HANDSHAKES_PER_SECOND: u32 = 10;
    /// The shortest delay before a node reconnects after a `rejected` frame, in seconds,
    /// whatever `retryAfterS` says. A `rejected` that arrives before the node verified the
    /// hub's proof is treated as "reconnect after this delay (with backoff)", nothing more.
    pub const MIN_RECONNECT_DELAY_S: u32 = 5;
}

/// A JSON Schema for a string enumeration whose receivers accept values of later
/// versions: the known values, or any other string.
pub(crate) fn open_enum_schema(description: &str, known: &[&str]) -> schemars::Schema {
    schemars::json_schema!({
        "description": description,
        "type": "string",
        "anyOf": [
            { "enum": known },
            { "description": "A value defined by a later version; receivers treat it as unknown." }
        ]
    })
}

/// A protocol version. Minor versions add optional fields, frame types, event kinds and
/// enum values; a new major version may change commands and events incompatibly but keeps
/// the stable core (see the module documentation).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolVersion {
    /// Incompatible changes.
    pub major: u16,
    /// Compatible additions.
    pub minor: u16,
}

impl ProtocolVersion {
    /// Creates a version.
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// The version both sides use, as decided by the hub: the lower of the two minors when
    /// the majors match, `None` when they differ. Each side only sends what the negotiated
    /// version defines.
    pub fn negotiate(hub: Self, node: Self) -> Option<Self> {
        (hub.major == node.major).then(|| Self::new(hub.major, hub.minor.min(node.minor)))
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// A frame from node to hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
#[allow(
    clippy::large_enum_variant,
    reason = "messages are built once and serialised immediately; boxing buys nothing"
)]
pub enum NodeFrame {
    /// First frame of a connection.
    Hello(Hello),
    /// The node's proof, sent after it verified the hub's proof.
    Authenticate(Authenticate),
    /// Periodic state. Latest-only, never queued.
    Heartbeat(Heartbeat),
    /// Changed node information. Latest-only, never queued.
    NodeInfo(NodeInfo),
    /// Events from the outbox.
    EventBatch(EventBatch),
    /// The answer to a `probe` command. Latest-only, never queued.
    ProbeResult(ProbeResult),
}

/// A frame from hub to node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
#[allow(
    clippy::large_enum_variant,
    reason = "messages are built once and serialised immediately; boxing buys nothing"
)]
pub enum HubFrame {
    /// The hub's nonce and proof.
    Challenge(Challenge),
    /// The handshake succeeded.
    Welcome(Welcome),
    /// The handshake failed or the connection is being closed; the hub closes the socket
    /// after sending it.
    Rejected(Rejected),
    /// Cumulative acknowledgement of committed events.
    Ack(Ack),
    /// Start an attempt.
    StartJob(StartJob),
    /// Stop an attempt.
    StopJob(StopJob),
    /// Upload attachments of an attempt.
    Collect(Collect),
    /// Tell the agent of a running attempt something (protocol 1.4).
    Message(JobMessage),
    /// Re-probe resources and runtimes now.
    Probe(Probe),
    /// Changed settings for this node.
    Config(NodeSettings),
}

/// Errors when encoding or decoding a frame.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The frame exceeds [`limits::MAX_FRAME_BYTES`].
    #[error("frame of {len} bytes exceeds the limit of {max} bytes")]
    TooLarge {
        /// The frame's size.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// The frame is not valid JSON for the expected type.
    #[error("invalid frame: {0}")]
    Json(#[from] serde_json::Error),
}

/// Serialises a frame and checks the size limit.
pub fn encode_frame<T: Serialize>(frame: &T) -> Result<String, FrameError> {
    let text = serde_json::to_string(frame)?;
    check_size(text.len())?;
    Ok(text)
}

/// Checks the size limit and parses a frame.
pub fn decode_frame<T: DeserializeOwned>(text: &str) -> Result<T, FrameError> {
    check_size(text.len())?;
    Ok(serde_json::from_str(text)?)
}

fn check_size(len: usize) -> Result<(), FrameError> {
    if len > limits::MAX_FRAME_BYTES {
        Err(FrameError::TooLarge {
            len,
            max: limits::MAX_FRAME_BYTES,
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation() {
        let hub = ProtocolVersion::new(1, 3);
        assert_eq!(
            ProtocolVersion::negotiate(hub, ProtocolVersion::new(1, 1)),
            Some(ProtocolVersion::new(1, 1))
        );
        assert_eq!(
            ProtocolVersion::negotiate(hub, ProtocolVersion::new(1, 5)),
            Some(ProtocolVersion::new(1, 3))
        );
        assert_eq!(
            ProtocolVersion::negotiate(hub, ProtocolVersion::new(2, 0)),
            None
        );
    }

    #[test]
    fn oversized_frames_are_refused() {
        let big = "x".repeat(limits::MAX_FRAME_BYTES + 1);
        assert!(matches!(
            encode_frame(&big),
            Err(FrameError::TooLarge { .. })
        ));
        assert!(matches!(
            decode_frame::<String>(&big),
            Err(FrameError::TooLarge { .. })
        ));
    }
}
