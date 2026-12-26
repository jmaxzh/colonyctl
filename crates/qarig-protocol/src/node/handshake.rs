use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::ProtocolVersion;
use super::auth::{AccountHmacKey, AuthProof, BlobToken, Nonce, TokenId};
use super::heartbeat::RunningAttempt;
use super::open_enum_schema;
use crate::Timestamp;
use crate::config::McpCommandRule;
use crate::domain::{ModelInfo, Permissions, Platform, RuntimeId};
use crate::ids::{
    BootId, Generation, InstanceId, JobId, Label, LeaseEpoch, NodeName, RepoName, ResourceName,
    Seq, StreamId,
};

/// The name and version of a program speaking the protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Software {
    /// For example `qarig`.
    pub name: String,
    /// For example `0.1.0`.
    pub version: String,
}

/// The node's first frame. It is not authenticated yet: the hub changes no state because
/// of it (it only looks up the token id), and everything in it may be seen by whoever
/// holds the other end of the socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    /// The highest protocol version the node speaks.
    pub protocol: ProtocolVersion,
    /// The public id of the node's token. The hub derives the node's identity from it.
    pub token_id: TokenId,
    /// A fresh nonce.
    pub node_nonce: Nonce,
    /// The node's installation instance.
    pub node_instance: InstanceId,
    /// The node's current boot.
    pub boot_id: BootId,
    /// The node's event stream.
    pub stream_id: StreamId,
    /// The stream's generation for this run of the node program.
    pub generation: Generation,
    /// The node program.
    pub software: Software,
}

/// The hub's answer to `hello`: its nonce and its proof. The node verifies the proof
/// before revealing anything about its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Challenge {
    /// The highest protocol version the hub speaks.
    pub protocol: ProtocolVersion,
    /// The hub's installation instance.
    pub hub_instance: InstanceId,
    /// A fresh nonce.
    pub hub_nonce: Nonce,
    /// HMAC over the transcript with role `hub`.
    pub hub_proof: AuthProof,
}

/// The node's proof, together with the state the hub reconciles against.
///
/// `ackedSeq`, `highestLeaseEpoch` and `highestJobId` let the hub notice that it lost
/// state (for example after a restore from a backup): if any of them is higher than the
/// hub's own record, the hub records the lost range of events as a gap, raises its
/// counters above the reported values, replaces its instance id and reconciles before it
/// assigns new work (`docs/protocol.md` §7.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Authenticate {
    /// HMAC over the transcript with role `node`.
    pub node_proof: AuthProof,
    /// The highest sequence number the node has assigned in this stream, if any.
    pub highest_seq: Option<Seq>,
    /// The node's cumulative acknowledgement position in this stream: every event with a
    /// lower or equal `seq` was acknowledged by a hub and deleted from the outbox (one
    /// less than the outbox's smallest remaining `seq`). `None` when nothing was
    /// acknowledged yet.
    pub acked_seq: Option<Seq>,
    /// The highest lease epoch the node has seen in any `start_job`, if any.
    pub highest_lease_epoch: Option<LeaseEpoch>,
    /// The highest job id the node has seen in any `start_job`, if any.
    pub highest_job_id: Option<JobId>,
    /// The highest lease epoch in the node's records from another registration (another hub,
    /// or another name on this one), if any (protocol 1.2). The hub gives out only higher
    /// ones, so that an epoch still names one attempt on the node; it is no sign that the hub
    /// lost state, as `highest_lease_epoch` can be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_lease_epoch: Option<LeaseEpoch>,
    /// What the node offers.
    pub info: NodeInfo,
    /// Attempts the node is executing or has not finished reporting.
    pub running: Vec<RunningAttempt>,
}

/// The handshake succeeded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Welcome {
    /// The node's name, derived from its token.
    pub node: NodeName,
    /// The negotiated version, or `None` when the major versions differ (only the stable
    /// core may then be used: the node uploads its backlog and receives no work).
    pub protocol: Option<ProtocolVersion>,
    /// The highest sequence number of this stream the hub has committed with no gaps
    /// below it, or `None` if the hub has none: at least `authenticate.ackedSeq` (events
    /// the node deleted are never waited for). The node resends every event after it.
    pub last_acked_seq: Option<Seq>,
    /// Whether the hub will assign new work to this node now.
    pub accepts_new_work: bool,
    /// Why new work is paused, when it is.
    pub paused_reason: Option<PauseReason>,
    /// How often the node sends heartbeats, in seconds.
    pub heartbeat_interval_s: u32,
    /// The hub's clock when sending this frame.
    pub hub_time: Timestamp,
    /// A bearer token for the blob endpoint, bound to this node and valid while this
    /// connection is open.
    pub blob_token: BlobToken,
    /// The installation's key for account HMACs, sent from protocol 1.1 on: the node
    /// turns agent account ids into `HMAC-SHA256(key, id)` before they leave it. `None`
    /// when the negotiated version is 1.0 (or the majors differ).
    #[serde(default)]
    pub account_hmac_key: Option<AccountHmacKey>,
}

/// Why new work is paused. A node treats any value, `Unknown` included, as "paused" and
/// keeps uploading its backlog. The API shows it as `NodeView.pausedReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PauseReason {
    /// The protocol major versions differ.
    IncompatibleVersion,
    /// An instance changed, or the hub found it lost state; it reconciles running attempts
    /// first.
    Reconciling,
    /// The node is being drained (`qarig node drain`).
    Draining,
    /// The node is disabled on the hub.
    Disabled,
    /// A reason of a later version. Only received, never sent.
    #[serde(other)]
    Unknown,
}

impl PauseReason {
    const KNOWN: &'static [&'static str] = &[
        "incompatible_version",
        "reconciling",
        "draining",
        "disabled",
    ];
}

impl JsonSchema for PauseReason {
    fn schema_name() -> Cow<'static, str> {
        "PauseReason".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        open_enum_schema(
            "Why new work is paused. Receivers treat values they do not know as paused.",
            Self::KNOWN,
        )
    }
}

/// The handshake failed or the connection is closed by the hub.
///
/// A `rejected` that arrives before the node verified `challenge.hubProof` is not
/// authenticated: the node ignores its code and `retryAfterS` and only reconnects after a
/// backoff of at least [`super::limits::MIN_RECONNECT_DELAY_S`]. Only a `rejected` sent
/// after the hub's proof was verified (instead of `welcome`, or later on the connection)
/// may change what the node does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Rejected {
    /// Why.
    pub code: RejectCode,
    /// A human-readable explanation.
    pub message: String,
    /// When the node should try again, in seconds (at least
    /// [`super::limits::MIN_RECONNECT_DELAY_S`]); `None` means do not retry
    /// automatically. Before the hub's proof is verified, `None` is treated like any
    /// other value: reconnect after a backoff.
    pub retry_after_s: Option<u32>,
}

/// Why the hub rejected or closed a connection.
///
/// The hub only sends codes defined in the version the node announced in `hello`. A code
/// the node does not know is read as `Unknown` and handled through `retryAfterS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RejectCode {
    /// Unknown token id, or wrong proof. Token ids are public: an unknown id is rejected
    /// before `challenge`, a wrong proof after `authenticate`.
    AuthFailed,
    /// The node's frames cannot be understood at all.
    UnsupportedVersion,
    /// The generation is lower than one the hub has seen for this stream: another process
    /// already speaks for this stream. Sent only after authentication. Because the data
    /// directory is locked, the node holding the lock may start a new stream (see
    /// `docs/protocol.md` §7.1).
    StaleGeneration,
    /// The hub has received events of this stream with a higher `seq` than the node
    /// reports in `authenticate.highestSeq`: the node's outbox was restored or copied. The
    /// node starts a new stream, moves its unsent events to it and reconnects.
    StaleStream,
    /// A newer authenticated connection of this node (any stream) replaced this one. The
    /// hub keeps one connection per node.
    Superseded,
    /// The node was removed or disabled on the hub. Sent only after authentication.
    NodeDisabled,
    /// A handshake frame did not arrive in time.
    HandshakeTimeout,
    /// A frame violated the protocol.
    ProtocolError,
    /// The hub is shutting down.
    HubShuttingDown,
    /// A code of a later version. Only received, never sent.
    #[serde(other)]
    Unknown,
}

impl RejectCode {
    const KNOWN: &'static [&'static str] = &[
        "auth_failed",
        "unsupported_version",
        "stale_generation",
        "stale_stream",
        "superseded",
        "node_disabled",
        "handshake_timeout",
        "protocol_error",
        "hub_shutting_down",
    ];
}

impl JsonSchema for RejectCode {
    fn schema_name() -> Cow<'static, str> {
        "RejectCode".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        open_enum_schema(
            "Why the hub rejected or closed a connection. Receivers treat codes they do not know as unknown and follow `retryAfterS`.",
            Self::KNOWN,
        )
    }
}

/// The operating system of a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OsInfo {
    /// The family, if known.
    pub platform: Option<Platform>,
    /// A display name, for example `Windows 11` or `macOS 15`.
    pub name: String,
    /// The version string.
    pub version: String,
    /// The CPU architecture, for example `x86_64` or `aarch64`.
    pub arch: String,
}

/// A runtime as detected on a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    /// The runtime.
    pub runtime: RuntimeId,
    /// Whether its CLI was found.
    pub installed: bool,
    /// The CLI version, if found.
    pub version: Option<String>,
    /// Whether the CLI is logged in, if that can be told.
    pub logged_in: Option<bool>,
    /// Subscription or API billing, if that can be told.
    pub billing_mode: Option<String>,
    /// Problems found (unknown version, duplicate installations, API key in the
    /// environment).
    pub warnings: Vec<String>,
    /// What the node can do with this runtime (protocol 1.1). `None` (a node of 1.0)
    /// means none of it.
    #[serde(default)]
    pub capabilities: Option<RuntimeCapabilities>,
    /// The models its account can use, as the CLI lists them, without hidden ones (protocol
    /// 1.6). Empty when that is not known: a node of an older version, a runtime without such
    /// a list, or an own model provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelInfo>,
    /// The model a job gets for which neither its dispatch nor its definition names one
    /// (protocol 1.6). `None`: whatever the CLI is configured to use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_model: Option<String>,
}

/// What a node can do with a runtime (protocol 1.1). A capability that is `false` or
/// missing is not supported; the hub gives such a node no job that needs it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeCapabilities {
    /// The node runs the definition's skills (bundles from `start_job.bundles`).
    #[serde(default)]
    pub skills: bool,
    /// The node receives the agent's telemetry (per-request usage).
    #[serde(default)]
    pub telemetry: bool,
    /// The runtime reports a structured verdict (`verdict = "structured"`).
    #[serde(default)]
    pub structured_verdict: bool,
}

/// An exclusive resource declared on a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResourceInfo {
    /// Its name.
    pub name: ResourceName,
    /// A description from `node.toml`.
    pub description: Option<String>,
}

/// What a node offers and allows. Sent in `authenticate` and whenever it changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeInfo {
    /// The node program.
    pub software: Software,
    /// The operating system.
    pub os: OsInfo,
    /// Whether the node runs in an interactive desktop session (on Windows: session id
    /// other than 0), if that can be told.
    pub interactive_session: Option<bool>,
    /// Detected runtimes.
    pub runtimes: Vec<RuntimeInfo>,
    /// Declared resources.
    pub resources: Vec<ResourceInfo>,
    /// Labels for scheduling.
    pub labels: Vec<Label>,
    /// How many attempts the node runs at once.
    pub max_parallel: u32,
    /// Runtimes the node's owner allows.
    pub allowed_runtimes: Vec<RuntimeId>,
    /// The highest permission level the node's owner allows.
    pub max_permissions: Permissions,
    /// Whether inline (unnamed) agent definitions are accepted.
    pub accepts_inline_definitions: bool,
    /// MCP server commands the node allows (`[policy] mcp_commands`), so the hub can
    /// refuse a dispatch no node can run (`unsatisfiable_requirements`, `mcp_command`).
    /// An entry is a command (any arguments) or, from protocol 1.1, an array of a command
    /// and a required argument prefix. `authenticate` reaches the hub before the version
    /// is negotiated, so a node sends array entries only when the hub's version in
    /// `challenge` is 1.1 or later.
    pub mcp_commands: Vec<McpCommandRule>,
    /// URL prefixes of MCP servers the node allows (`[policy] mcp_urls`, protocol 1.1).
    #[serde(default)]
    pub mcp_urls: Vec<String>,
    /// Names of the `${node:NAME}` secrets MCP server definitions may refer to (`[policy]
    /// mcp_secrets`, protocol 1.1).
    #[serde(default)]
    pub mcp_secrets: Vec<String>,
    /// Directories under which directory workspaces are allowed (`[policy]
    /// workspace_roots`, resolved), so the hub can refuse a dispatch no node can run
    /// (`unsatisfiable_requirements`, `workspace`). The node checks again on `start_job`.
    /// The checkout of every repository in `repos` and `[node] worktree_root` are listed
    /// here too: a directory workspace may lie in them, for example the worktree of an
    /// earlier job.
    pub workspace_roots: Vec<String>,
    /// The repositories registered on the node (`[repos.<name>]`, protocol 1.2), which
    /// `git_worktree` and `repository` workspaces name. Empty for an older node, which gets
    /// no such job.
    #[serde(default)]
    pub repos: Vec<RepoInfo>,
    /// Whether the node runs agents with its own Codex plugins and MCP servers (`[policy]
    /// allow_user_plugins`, protocol 1.2). `false` for an older node, which gets no job
    /// whose definition sets `userPlugins`.
    #[serde(default)]
    pub user_plugins: bool,
    /// Whether agents on this node can report the results of checks one by one (protocol
    /// 1.3). `false` for an older node, which gets no job with checks.
    #[serde(default)]
    pub checks: bool,
    /// Whether the node can continue the work of an earlier job (protocol 1.4).
    #[serde(default)]
    pub continues: bool,
    /// Whether the node takes code and files of the dispatching machine (`StartJob.code`,
    /// `StartJob.files`; protocol 1.5).
    #[serde(default)]
    pub files: bool,
    /// Whether the node runs commands without an agent (protocol 1.8, `[policy]
    /// allow_commands`).
    #[serde(default)]
    pub commands: bool,
}

/// A repository registered on a node (protocol 1.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RepoInfo {
    /// Its name in the node's `node.toml`. The same name on several nodes means the same
    /// repository, wherever each keeps it.
    pub name: RepoName,
}
